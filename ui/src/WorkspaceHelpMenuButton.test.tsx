import { beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => ({
  executeDesktopCommand: vi.fn(async () => undefined),
  toast: vi.fn(),
  formatMessage: vi.fn((d: { id: string }) => d.id),
  useSettings: vi.fn(() => ({ settings: { witcodeEndpointOrigin: "https://example.com" } })),
}));

vi.mock("@/hooks/usePlatform.js", () => ({
  usePlatform: () => ({ executeDesktopCommand: h.executeDesktopCommand, openCommunity: vi.fn() }),
}));
vi.mock("@/hooks/useSettingService.js", () => ({ useSettings: h.useSettings }));
vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: { formatMessage: h.formatMessage } }),
}));
vi.mock("@/components/ui/toast.js", () => ({ toast: h.toast }));
vi.mock("@/hooks/useDesktopUpdateMenu.js", () => ({
  useDesktopUpdateMenu: () => ({ visible: false }),
}));
vi.mock("@/hooks/useVulnerabilityReportUrl.js", () => ({
  useVulnerabilityReportUrl: () => ({ url: undefined, loading: false }),
}));
vi.mock("@/feedback/feedbackStore.js", () => ({
  useFeedbackStore: (selector: (s: unknown) => unknown) =>
    selector({ openSubmit: vi.fn(), openFeatureRequest: vi.fn() }),
}));
vi.mock("@/lib/helpMenuActions.js", () => ({
  createHelpMenuActionHandlers: () => ({
    openProductDocs: vi.fn(),
    openIssueReport: vi.fn(),
    exportLogs: vi.fn(),
  }),
}));
vi.mock("@/preinstalled-tools/index.js", () => ({ PreinstalledToolsDialog: () => null }));
vi.mock("@/WitCodeEndpointDialog.js", () => ({ WitCodeEndpointDialog: () => null }));

// Capture DropdownMenuItem props without rendering the full Radix tree.
const rendered = vi.hoisted(() => ({ items: [] as Array<Record<string, unknown>> }));
vi.mock("@/components/ui/dropdown-menu.js", () => {
  const Item = (props: Record<string, unknown>) => {
    rendered.items.push(props);
    return null;
  };
  return {
    DropdownMenu: ({ children }: { children?: unknown }) => children,
    DropdownMenuContent: ({ children }: { children?: unknown }) => children,
    DropdownMenuItem: Item,
    DropdownMenuSeparator: () => null,
    DropdownMenuTrigger: ({ children }: { children?: unknown }) => children,
  };
});
vi.mock("@/components/ui/button.js", () => ({ Button: () => null }));
vi.mock("@/components/ui/badge.js", () => ({ Badge: () => null }));
vi.mock("@/ControlHintTooltip.js", () => ({ ControlHintTooltip: ({ children }: { children?: unknown }) => children }));
vi.mock("@/components/lib/utils.js", () => ({ cn: (...parts: unknown[]) => parts.join(" ") }));

import { renderToStaticMarkup } from "react-dom/server";
import { createElement } from "react";
import { WorkspaceHelpMenuButton } from "@/WorkspaceHelpMenuButton.js";

describe("WorkspaceHelpMenuButton desktop commands", () => {
  beforeEach(() => {
    h.executeDesktopCommand.mockClear();
    h.toast.mockClear();
    rendered.items.length = 0;
  });

  it("exposes clearAllData and calls the command without renderer confirmation", () => {
    renderToStaticMarkup(createElement(WorkspaceHelpMenuButton, { isDesktop: true }));
    const item = rendered.items.find(
      (candidate) => candidate["data-testid"] === "workspace-help-menu-clear-all-data",
    );
    expect(item).toBeDefined();
    (item?.onSelect as () => void)();
    expect(h.executeDesktopCommand).toHaveBeenCalledWith("clearAllData");
    expect(h.toast).not.toHaveBeenCalled();
  });

  it("gates endpoint entries to the test build", () => {
    renderToStaticMarkup(createElement(WorkspaceHelpMenuButton, { isDesktop: true }));
    const custom = rendered.items.find(
      (candidate) => candidate["data-testid"] === "workspace-help-menu-endpoint-custom",
    );
    // Shared WITCODE_ENV is "test" in the test bundle.
    expect(custom).toBeDefined();
    const production = rendered.items.find(
      (candidate) => candidate.children === "titleBar.menu.help.witcodeEndpoint.production",
    );
    expect(production).toBeDefined();
  });
});
