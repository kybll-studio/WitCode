import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { IPlatformService, Locale, UpdateStatePayload } from "@witcode/shared";

const toastMock = vi.hoisted(() => vi.fn());
vi.mock("@/components/ui/toast.js", () => ({ toast: toastMock }));

import { WitCodeIntlProvider } from "@/i18n/IntlProvider.js";
import {
  UpdateStatusDialogController,
  createUpdateStatusDialogLinkHandler,
} from "@/UpdateStatusDialogController.js";
import {
  UpdateStatusIdleDialog,
  formatUpdateDialogMessageWithFallback,
} from "@/UpdateStatusDialog.js";
import {
  UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
  type UpdateStatusSurfaceMode,
} from "@/updateStatusModel.js";

const idleState: UpdateStatePayload = { kind: "idle", enabled: false };
const checkingState: UpdateStatePayload = { kind: "checking", enabled: true };
const availableState: UpdateStatePayload = {
  kind: "update-available",
  enabled: true,
  version: "4.3.0",
};
const downloadedState: UpdateStatePayload = {
  kind: "update-downloaded",
  enabled: true,
  version: "4.3.0",
};

function renderController({
  locale = "en-US",
  mode = "window",
  updateState = null,
  updateStateError = null,
  onOpenChange = vi.fn(),
}: {
  locale?: Locale;
  mode?: UpdateStatusSurfaceMode;
  updateState?: UpdateStatePayload | null;
  updateStateError?: string | null;
  onOpenChange?: (open: boolean) => void;
} = {}) {
  const platform = {} as unknown as IPlatformService;
  const markup = renderToStaticMarkup(
    createElement(WitCodeIntlProvider, {
      initialLocale: locale,
      children: createElement(UpdateStatusDialogController, {
        platform,
        version: null,
        updateState,
        updateStateError,
        open: true,
        onOpenChange,
        mode,
        edgeToEdge: true,
        showOverlay: false,
      }),
    }),
  );
  return { markup, onOpenChange };
}

describe("UpdateStatusDialogController standalone window surfaces", () => {
  it("renders a loading surface instead of closing before the state snapshot loads", () => {
    const { markup, onOpenChange } = renderController();
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(markup).toContain('role="dialog"');
    expect(markup).toContain('aria-labelledby="update-status-idle-title"');
    expect(markup).toContain("Check for updates");
    expect(markup).toContain("Checking for updates...");
    expect(markup).toContain(">Close<");
  });

  it("renders an honest no-update surface for idle state without self-closing", () => {
    const { markup, onOpenChange } = renderController({ updateState: idleState });
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(markup).toContain("No updates are available right now.");
    expect(markup).toContain(">Close<");
    expect(markup).not.toContain("Download update");
  });

  it("uses the Chinese fallback copy for no-update before locale keys land", () => {
    const { markup } = renderController({ locale: "zh-CN", updateState: idleState });
    expect(markup).toContain("检查更新");
    expect(markup).toContain("当前没有可用更新。");
    expect(markup).toContain("关闭");
  });

  it("shows checking state text while a check is in progress", () => {
    const { markup } = renderController({ updateState: checkingState });
    expect(markup).toContain("Checking for updates...");
  });

  it("shows an explicit error surface when the status snapshot failed", () => {
    const { markup, onOpenChange } = renderController({
      updateStateError: "bridge down",
    });
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(markup).toContain('role="alert"');
    expect(markup).toContain("Update check failed: bridge down");
    expect(markup).toContain(">Close<");
  });

  it("keeps the normal update dialog and actions when an update is available", () => {
    const { markup } = renderController({ updateState: availableState });
    expect(markup).toContain("New version");
    expect(markup).toContain("v4.3.0");
    expect(markup).toContain("Download update");
    expect(markup).toContain("Later");
    expect(markup).not.toContain('id="update-status-idle-title"');
  });

  it("keeps the downloaded dialog with restart action", () => {
    const { markup } = renderController({ updateState: downloadedState });
    expect(markup).toContain("v4.3.0");
    expect(markup).toContain("is ready");
    expect(markup).toContain("Restart to update");
  });

  it("returns nothing in in-app dialog mode when there is no display version", () => {
    const { markup } = renderController({ mode: "dialog", updateState: idleState });
    expect(markup).toBe("");
  });
});

describe("UpdateStatusDialogController release notes link wiring", () => {
  beforeEach(() => {
    toastMock.mockReset();
  });

  it("routes http/https through openExternal and rejects other schemes with a deduped toast", () => {
    const openExternal = vi.fn();
    const platform = { openExternal } as unknown as Pick<IPlatformService, "openExternal">;
    const intl = {
      formatMessage: ({ id }: { id: string }) =>
        id === "updateReady.openExternalFailed" ? "only http/https allowed" : id,
    };
    const handleLink = createUpdateStatusDialogLinkHandler(platform, intl);

    expect(handleLink("https://example.com/notes")).toBe(true);
    expect(openExternal).toHaveBeenCalledWith("https://example.com/notes");
    expect(toastMock).not.toHaveBeenCalled();

    expect(handleLink("file:///C:/Windows/System32/calc.exe")).toBe(false);
    expect(handleLink("javascript:alert(1)")).toBe(false);
    expect(openExternal).toHaveBeenCalledTimes(1);
    expect(toastMock).toHaveBeenCalledTimes(2);
    expect(toastMock).toHaveBeenLastCalledWith("only http/https allowed", {
      variant: "warning",
      dedupeKey: UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
    });
  });
});

describe("UpdateStatusIdleDialog", () => {
  const intl = {
    formatMessage: ({ id }: { id: string }, values?: Record<string, string | number>) => {
      const messages: Record<string, string> = {
        "titleBar.menu.help.checkForUpdates": "Check for updates",
        "desktopMenu.help.checkingForUpdates": "Checking for updates...",
        "update.toast.error": "Update check failed: {error}",
        "common.close": "Close",
      };
      let message = messages[id] ?? id;
      for (const [key, value] of Object.entries(values ?? {})) {
        message = message.replaceAll(`{${key}}`, String(value));
      }
      return message;
    },
  };

  it("renders nothing when closed", () => {
    expect(
      renderToStaticMarkup(
        createElement(UpdateStatusIdleDialog, {
          edgeToEdge: true,
          idleState: "no-update",
          intl,
          locale: "en-US",
          onClose: () => {},
          open: false,
        }),
      ),
    ).toBe("");
  });

  it("falls back to a localized literal only when the locale key is missing", () => {
    const missingIntl = { formatMessage: ({ id }: { id: string }) => id };
    const presentIntl = {
      formatMessage: ({ id }: { id: string }) =>
        id === "updateDialog.noUpdateDescription" ? "已是最新版本" : id,
    };
    const fallback = { "zh-CN": "当前没有可用更新。", "en-US": "No updates are available right now." };

    expect(
      formatUpdateDialogMessageWithFallback(
        missingIntl,
        "en-US",
        "updateDialog.noUpdateDescription",
        fallback,
      ),
    ).toBe("No updates are available right now.");
    expect(
      formatUpdateDialogMessageWithFallback(
        missingIntl,
        "zh-CN",
        "updateDialog.noUpdateDescription",
        fallback,
      ),
    ).toBe("当前没有可用更新。");
    expect(
      formatUpdateDialogMessageWithFallback(
        missingIntl,
        "ja-JP",
        "updateDialog.noUpdateDescription",
        fallback,
      ),
    ).toBe("No updates are available right now.");
    expect(
      formatUpdateDialogMessageWithFallback(
        presentIntl,
        "zh-CN",
        "updateDialog.noUpdateDescription",
        fallback,
      ),
    ).toBe("已是最新版本");
  });
});
