import { useCallback, useEffect, useRef, useState } from "react";
import { CheckIcon, LoaderCircle } from "lucide-react";
import {
  BROWSER_USE_DEFAULT_BROWSER_NAMES,
  BROWSER_USE_EXTENSIONS_PAGE_URLS,
  DEFAULT_BROWSER_USE_DEFAULT_BROWSER,
  browserUseDefaultBrowserSchema,
  type BrowserUseExtensionBrowser,
  type ChromeExtensionBridgeStatus,
  type IPlatformService,
} from "@witcode/shared";
import {
  TID_SETTINGS_BROWSER_DEFAULT_BROWSER_ITEM,
  TID_SETTINGS_BROWSER_DEFAULT_BROWSER_TRIGGER,
  TID_SETTINGS_BROWSER_EXTENSION_ROW,
  TID_SETTINGS_BROWSER_EXTENSION_STATUS,
  TID_SETTINGS_BROWSER_EXTENSIONS_PAGE_LINK,
  testId,
} from "@witcode/shared/test-ids";
import { Button } from "@/components/ui/button.js";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select.js";
import { toast } from "@/components/ui/toast.js";
import { usePlatform } from "@/hooks/usePlatform.js";
import { useSettings } from "@/hooks/useSettingService.js";
import { useBaseWorkspaceServices } from "@/hooks/useWorkspaceServices.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { logger } from "@/logger.js";
import { SettingsRow } from "@/settings/SettingsPageParts.js";

/** Explicit capability probes: only treat optional platform methods as available when callable. */
export function isChromeExtensionBridgeStatusAvailable(
  platform: Pick<IPlatformService, "getChromeExtensionBridgeStatus"> | null | undefined,
): boolean {
  return typeof platform?.getChromeExtensionBridgeStatus === "function";
}

export function isChromeExtensionDirectoryOpenAvailable(
  platform: Pick<IPlatformService, "openChromeExtensionDirectory"> | null | undefined,
): boolean {
  return typeof platform?.openChromeExtensionDirectory === "function";
}

export function isBrowserExtensionsPageOpenAvailable(
  platform: Pick<IPlatformService, "openBrowserExtensionsPage"> | null | undefined,
): boolean {
  return typeof platform?.openBrowserExtensionsPage === "function";
}

export type OpenChromeExtensionDirectoryOutcome =
  | { ok: true }
  | { ok: false; error?: string; thrown?: unknown };

/**
 * Invokes `openChromeExtensionDirectory` without letting a rejection escape as an unhandled
 * promise; callers toast/log the returned failure while the UI stays usable.
 */
export async function attemptOpenChromeExtensionDirectory(
  platform: Pick<IPlatformService, "openChromeExtensionDirectory"> | null | undefined,
): Promise<OpenChromeExtensionDirectoryOutcome> {
  const openDirectory = platform?.openChromeExtensionDirectory;
  if (typeof openDirectory !== "function") {
    return { ok: false, error: "openChromeExtensionDirectory is unavailable on this platform" };
  }
  try {
    const result = await openDirectory.call(platform);
    if (result.success) return { ok: true };
    return { ok: false, error: result.error };
  } catch (error) {
    return { ok: false, thrown: error };
  }
}

/**
 * 「默认浏览器」下拉，以及选了 Chrome / Edge 时该浏览器的扩展连接状态；放在「启用浏览器控制」开关之后。
 * 设置只读写本机 base host（Host 每次 discovery 现读）；连接状态唯一来源是 Main 的扩展 backend。
 * spec：docs/browser-use/2026-11-18-chrome-extension-backend-spec.md §5.1、§8
 */
export function DefaultBrowserSettings() {
  const { intl } = useWitCodeIntl();
  const { settings, update } = useSettings({ services: useBaseWorkspaceServices() });
  const [saving, setSaving] = useState(false);
  const label = intl.formatMessage({ id: "settings.browser.otherBrowser.defaultBrowser" });
  const value = settings?.browserUseDefaultBrowser ?? DEFAULT_BROWSER_USE_DEFAULT_BROWSER;

  const handleValueChange = async (rawValue: string) => {
    const parsed = browserUseDefaultBrowserSchema.safeParse(rawValue);
    if (!parsed.success || parsed.data === value) return;
    setSaving(true);
    try {
      await update({ browserUseDefaultBrowser: parsed.data });
    } catch (error) {
      logger.warn("[settings] 更新默认浏览器失败", { error: String(error) });
      toast(intl.formatMessage({ id: "settings.browser.otherBrowser.saveError" }));
    } finally {
      setSaving(false);
    }
  };

  return (
    <>
      <SettingsRow
        searchId="settings.browser.otherBrowser.defaultBrowser"
        label={label}
        description={intl.formatMessage({
          id: "settings.browser.otherBrowser.defaultBrowserDescription",
        })}
        control={
          <Select
            value={value}
            disabled={saving || !settings}
            onValueChange={(next) => void handleValueChange(next)}
          >
            <SelectTrigger
              size="lg"
              className="w-full min-w-0 justify-between"
              aria-label={label}
              data-testid={TID_SETTINGS_BROWSER_DEFAULT_BROWSER_TRIGGER}
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent position="popper" align="end" sideOffset={4}>
              {browserUseDefaultBrowserSchema.options.map((browser) => (
                <SelectItem
                  key={browser}
                  value={browser}
                  data-testid={testId(TID_SETTINGS_BROWSER_DEFAULT_BROWSER_ITEM, browser)}
                >
                  {intl.formatMessage({ id: `settings.browser.otherBrowser.option.${browser}` })}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        }
      />
      {value === "iab" ? null : <ExtensionBrowserConnectionRow browser={value} />}
    </>
  );
}

/** 「控制我的 Chrome / Edge」：已连接时只显示「已连接」；未连接时提示安装扩展并给出该浏览器的步骤。 */
export function ExtensionBrowserConnectionRow({
  browser,
}: {
  browser: BrowserUseExtensionBrowser;
}) {
  const platform = usePlatform();
  const { intl } = useWitCodeIntl();
  const [status, setStatus] = useState<ChromeExtensionBridgeStatus | null>(null);
  const [statusReadFailed, setStatusReadFailed] = useState(false);
  const [statusReadAttempt, setStatusReadAttempt] = useState(0);
  const [opening, setOpening] = useState(false);
  const liveStatusReceivedRef = useRef(false);
  const statusReadGenerationRef = useRef(0);
  const bridgeStatusAvailable = isChromeExtensionBridgeStatusAvailable(platform);
  const directoryOpenAvailable = isChromeExtensionDirectoryOpenAvailable(platform);
  const extensionsPageAvailable = isBrowserExtensionsPageOpenAvailable(platform);

  useEffect(() => {
    if (!bridgeStatusAvailable) {
      liveStatusReceivedRef.current = false;
      statusReadGenerationRef.current += 1;
      setStatus(null);
      setStatusReadFailed(false);
      return;
    }
    const readStatus = platform.getChromeExtensionBridgeStatus;
    if (typeof readStatus !== "function") return;
    let disposed = false;
    const generation = ++statusReadGenerationRef.current;
    liveStatusReceivedRef.current = false;
    // 依赖变化或手动重试：清掉上一轮状态与失败态，旧读取由 disposed/generation 丢弃。
    setStatus(null);
    setStatusReadFailed(false);
    const unsubscribe = platform.onChromeExtensionBridgeStatusChanged?.((next) => {
      if (disposed) return;
      liveStatusReceivedRef.current = true;
      setStatusReadFailed(false);
      setStatus(next);
    });
    const isStaleRead = () =>
      disposed ||
      statusReadGenerationRef.current !== generation ||
      liveStatusReceivedRef.current;
    void readStatus
      .call(platform)
      .then((next) => {
        if (isStaleRead()) return;
        setStatusReadFailed(false);
        setStatus(next);
      })
      .catch((error: unknown) => {
        if (isStaleRead()) return;
        setStatusReadFailed(true);
        logger.warn("[DefaultBrowserSettings] read status failed", error);
      });
    return () => {
      disposed = true;
      unsubscribe?.();
    };
  }, [bridgeStatusAvailable, platform, statusReadAttempt]);

  const retryStatusRead = useCallback(() => {
    setStatusReadFailed(false);
    setStatusReadAttempt((attempt) => attempt + 1);
  }, []);

  const handleOpenFolder = useCallback(async () => {
    if (!isChromeExtensionDirectoryOpenAvailable(platform)) return;
    setOpening(true);
    try {
      const outcome = await attemptOpenChromeExtensionDirectory(platform);
      if (!outcome.ok) {
        logger.warn(
          "[DefaultBrowserSettings] open folder failed",
          outcome.error ?? outcome.thrown,
        );
        toast(intl.formatMessage({ id: "settings.browser.otherBrowser.openFailed" }));
        return;
      }
      toast(intl.formatMessage({ id: "settings.browser.otherBrowser.openFolderSuccess" }));
    } finally {
      setOpening(false);
    }
  }, [intl, platform]);

  const extensionsPageUrl = BROWSER_USE_EXTENSIONS_PAGE_URLS[browser];
  const handleOpenExtensionsPage = useCallback(async () => {
    const openExtensionsPage = platform.openBrowserExtensionsPage;
    if (typeof openExtensionsPage !== "function") return;
    try {
      const result = await openExtensionsPage.call(platform, browser);
      if (result.result === "opened") {
        toast(intl.formatMessage({ id: "settings.browser.otherBrowser.extensionsPageOpened" }));
        return;
      }
      if (result.result === "copied") {
        toast(intl.formatMessage({ id: "settings.browser.otherBrowser.extensionsPageCopied" }));
        return;
      }
      toast(
        intl.formatMessage(
          { id: "settings.browser.otherBrowser.extensionsPageFailed" },
          { url: extensionsPageUrl },
        ),
      );
    } catch (error) {
      logger.warn("[DefaultBrowserSettings] open extensions page failed", error);
      toast(
        intl.formatMessage(
          { id: "settings.browser.otherBrowser.extensionsPageFailed" },
          { url: extensionsPageUrl },
        ),
      );
    }
  }, [browser, extensionsPageUrl, intl, platform]);

  const browserLabel = intl.formatMessage({
    id: `settings.browser.otherBrowser.option.${browser}`,
  });
  const browserName = BROWSER_USE_DEFAULT_BROWSER_NAMES[browser];
  const connected = status?.browsers.some((item) => item.name === browserName) === true;
  // 不包外层元素：SettingsRow 靠 first:border-t-0 画行间分隔线，包一层会让它变成首行而丢掉上边框。
  const label = (
    <span data-testid={testId(TID_SETTINGS_BROWSER_EXTENSION_ROW, browser)}>
      {intl.formatMessage({ id: `settings.browser.otherBrowser.control.${browser}` })}
    </span>
  );

  if (connected) {
    return (
      <SettingsRow
        label={label}
        control={
          <span
            role="status"
            data-testid={TID_SETTINGS_BROWSER_EXTENSION_STATUS}
            data-state="connected"
            className="inline-flex items-center gap-1 rounded-md bg-success-surface px-2 py-0.5 text-ui-sm text-success-surface-foreground"
          >
            <CheckIcon className="size-3.5" aria-hidden="true" />
            {intl.formatMessage({ id: "settings.browser.otherBrowser.connected" })}
          </span>
        }
      />
    );
  }

  const unavailable = status?.listening === false;
  const canOpenDirectory = directoryOpenAvailable && !unavailable;
  const detail = !bridgeStatusAvailable ? (
    <div className="text-ui-base text-foreground-subtle">
      {intl.formatMessage({ id: "settings.browser.otherBrowser.bridgeUnavailable" })}
    </div>
  ) : statusReadFailed ? (
    <div className="flex flex-wrap items-center gap-2 text-ui-base text-foreground-subtle">
      <span>{intl.formatMessage({ id: "settings.browser.otherBrowser.statusReadFailed" })}</span>
      <Button type="button" variant="outline" onClick={retryStatusRead}>
        {intl.formatMessage({ id: "common.retry" })}
      </Button>
    </div>
  ) : status ? (
    <div className="space-y-1 text-ui-base text-foreground-subtle">
      <div
        role="status"
        data-testid={TID_SETTINGS_BROWSER_EXTENSION_STATUS}
        data-state={unavailable ? "unavailable" : "notInstalled"}
      >
        {unavailable
          ? intl.formatMessage({ id: "settings.browser.otherBrowser.unavailable" })
          : intl.formatMessage(
              { id: "settings.browser.otherBrowser.notInstalled" },
              { browser: browserLabel },
            )}
      </div>
      {unavailable ? null : (
        <>
          <ExtensionSteps
            text={intl.formatMessage({
              id: `settings.browser.otherBrowser.steps.${browser}`,
            })}
            url={extensionsPageUrl}
            onOpen={extensionsPageAvailable ? () => void handleOpenExtensionsPage() : undefined}
          />
          <div className="break-all font-mono text-ui-sm select-text">
            {status.extensionDirectory}
          </div>
          {!directoryOpenAvailable ? (
            <div>{intl.formatMessage({ id: "settings.browser.otherBrowser.openFolderUnavailable" })}</div>
          ) : null}
        </>
      )}
    </div>
  ) : !directoryOpenAvailable ? (
    <div className="text-ui-base text-foreground-subtle">
      {intl.formatMessage({ id: "settings.browser.otherBrowser.openFolderUnavailable" })}
    </div>
  ) : null;

  return (
    <SettingsRow
      label={label}
      control={
        canOpenDirectory ? (
          <Button
            type="button"
            size="lg"
            variant="outline"
            disabled={opening}
            onClick={() => void handleOpenFolder()}
            className="min-w-24"
          >
            {opening ? <LoaderCircle className="size-4 animate-spin" aria-hidden="true" /> : null}
            {intl.formatMessage({ id: "settings.browser.otherBrowser.openFolder" })}
          </Button>
        ) : null
      }
      detail={detail}
    />
  );
}

/** 安装步骤里的扩展页地址做成可点的链接；不支持打开的平台（Web 远控）保持纯文字。 */
function ExtensionSteps({ text, url, onOpen }: { text: string; url: string; onOpen?: () => void }) {
  const [before, after = ""] = text.split("{url}");
  return (
    <div>
      {before}
      {onOpen ? (
        <button
          type="button"
          data-testid={TID_SETTINGS_BROWSER_EXTENSIONS_PAGE_LINK}
          onClick={onOpen}
          className="rounded-sm text-icon-blue underline-offset-2 outline-none hover:underline focus-visible:underline focus-visible:outline-2 focus-visible:outline-ring"
        >
          {url}
        </button>
      ) : (
        url
      )}
      {after}
    </div>
  );
}
