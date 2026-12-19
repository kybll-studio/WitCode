import { useMemo } from "react";
import type { AppUsageSessionUsage } from "@witcode/shared";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import {
  formatTodayClock,
  formatTodayDateTime,
  selectTodaySessions,
} from "@/settings/usage-stats/todayUsageModel.js";
import {
  formatCompactNumber,
  formatCompactTokenUsage,
} from "@/settings/usage-stats/usageStatsUiParts.js";

export function TodayUsageSessionTable({
  sessions,
}: {
  sessions?: readonly AppUsageSessionUsage[] | null;
}) {
  const { intl, locale } = useWitCodeIntl();
  const rows = useMemo(() => selectTodaySessions(sessions), [sessions]);
  const unnamedSession = intl.formatMessage({ id: "settings.usage.today.unnamedSession" });

  return (
    <section className="space-y-3 rounded-xl bg-surface p-4">
      <h3 className="text-ui-base font-medium text-foreground">
        {intl.formatMessage({ id: "settings.usage.today.sessionTableTitle" })}
      </h3>
      {rows.length === 0 ? (
        <div className="rounded-lg border border-dashed border-border px-4 py-6 text-center text-ui-base text-foreground-subtle">
          {intl.formatMessage({ id: "settings.usage.today.noSessionData" })}
        </div>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full min-w-80 text-ui-sm">
            <thead>
              <tr className="text-left text-foreground-subtle">
                <th scope="col" className="pb-2 pr-3 font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.session" })}
                </th>
                <th scope="col" className="pb-2 px-3 text-right font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.tokens" })}
                </th>
                <th scope="col" className="pb-2 px-3 text-right font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.requests" })}
                </th>
                <th scope="col" className="pb-2 pl-3 text-right font-normal">
                  {intl.formatMessage({ id: "settings.usage.today.table.lastActivity" })}
                </th>
              </tr>
            </thead>
            <tbody>
              {rows.map((session) => {
                const title = session.title?.trim() || unnamedSession;
                return (
                  <tr key={session.sessionId} className="border-t border-border/70 align-middle">
                    <td className="max-w-56 truncate py-2 pr-3 text-foreground" title={title}>
                      {title}
                    </td>
                    <td className="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums text-foreground">
                      {formatCompactTokenUsage(locale, session.totalTokens)}
                    </td>
                    <td className="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums text-foreground-subtle">
                      {formatCompactNumber(locale, session.requestCount)}
                    </td>
                    <td
                      className="whitespace-nowrap pl-3 py-2 text-right font-mono tabular-nums text-foreground-subtle"
                      title={formatTodayDateTime(locale, session.lastActivityAt)}
                    >
                      {formatTodayClock(locale, session.lastActivityAt)}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}