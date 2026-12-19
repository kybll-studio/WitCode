import { useMemo } from "react";
import type { AppUsageModelUsage } from "@witcode/shared";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { buildTodayModelRows } from "@/settings/usage-stats/todayUsageModel.js";
import {
  formatCompactNumber,
  formatCompactTokenUsage,
  formatPercent,
  resolveModelLabel,
} from "@/settings/usage-stats/usageStatsUiParts.js";

export function TodayUsageModelTable({
  models,
}: {
  models?: readonly AppUsageModelUsage[] | null;
}) {
  const { intl, locale } = useWitCodeIntl();
  const rows = useMemo(() => buildTodayModelRows(models), [models]);

  return (
    <section className="space-y-3 rounded-xl bg-surface p-4">
      <h3 className="text-ui-base font-medium text-foreground">
        {intl.formatMessage({ id: "settings.usage.today.modelTableTitle" })}
      </h3>
      {rows.length === 0 ? (
        <div className="rounded-lg border border-dashed border-border px-4 py-6 text-center text-ui-base text-foreground-subtle">
          {intl.formatMessage({ id: "settings.usage.today.noModelData" })}
        </div>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full min-w-72 text-ui-sm">
            <thead>
              <tr className="text-left text-foreground-subtle">
                <th scope="col" className="pb-2 pr-3 font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.model" })}
                </th>
                <th scope="col" className="pb-2 px-3 text-right font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.tokens" })}
                </th>
                <th scope="col" className="pb-2 px-3 text-right font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.requests" })}
                </th>
                <th scope="col" className="pb-2 pl-3 text-right font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.share" })}
                </th>
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => (
                <tr
                  key={row.modelId ?? "__unknown__"}
                  className="border-t border-border/70 align-middle"
                >
                  <td className="max-w-48 truncate py-2 pr-3 text-foreground" title={resolveModelLabel(intl, row.modelId)}>
                    {resolveModelLabel(intl, row.modelId)}
                  </td>
                  <td className="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums text-foreground">
                    {formatCompactTokenUsage(locale, row.totalTokens)}
                  </td>
                  <td className="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums text-foreground-subtle">
                    {formatCompactNumber(locale, row.requestCount)}
                  </td>
                  <td className="whitespace-nowrap pl-3 py-2 text-right font-mono tabular-nums text-foreground-subtle">
                    {formatPercent(locale, row.share)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}