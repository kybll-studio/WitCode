import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { APP_USAGE_RANGES } from "@witcode/shared";

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: { formatMessage: (descriptor: { id: string }) => descriptor.id },
    locale: "en-US",
  }),
}));

vi.mock("@/components/ui/tabs.js", () => ({
  Tabs: ({ children }: { children?: ReactNode }) => <div>{children}</div>,
  TabsList: ({ children }: { children?: ReactNode }) => <div>{children}</div>,
  TabsTrigger: ({ children, value }: { children?: ReactNode; value?: string }) => (
    <span data-range={value}>{children}</span>
  ),
}));

import {
  APP_USAGE_TAB_RANGES,
  AppUsageRangeTabs,
} from "@/settings/usage-stats/AppUsagePanel.js";

describe("AppUsageRangeTabs", () => {
  it("never renders a today tab because the fixed section owns today's data", () => {
    // 数据层 APP_USAGE_RANGES 包含 today；tabs 必须显式过滤，否则会出现没有文案的空 tab。
    expect(APP_USAGE_RANGES).toContain("today");
    expect(APP_USAGE_TAB_RANGES).toEqual(["7d", "30d"]);

    const html = renderToStaticMarkup(
      <AppUsageRangeTabs range="7d" onRangeChange={() => {}} />,
    );

    expect(html).toContain("settings.usage.range.7d");
    expect(html).toContain("settings.usage.range.30d");
    expect(html).not.toContain("settings.usage.range.today");
    expect(html).not.toContain('data-range="today"');
  });
});