/* oxlint-disable eslint(max-lines) -- Browser Plugin、Chrome 数据导入与清理共享同一平台状态机，拆分会扩大 pending/失败回收边界。 */
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { LoaderCircle } from "lucide-react";
import type {
  ChromeBrowserDataImportOptions,
  ChromeBrowserDataImportResult,
  IPlatformService,
} from "@witcode/shared";
import { Button } from "@/components/ui/button.js";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog.js";
import { Switch } from "@/components/ui/switch.js";
import { toast } from "@/components/ui/toast.js";
import { usePlatform } from "@/hooks/usePlatform.js";
import { useServices } from "@/hooks/useServices.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { invalidateDeferredDraftSessionForSkillChange } from "@/lib/witcodeDraftSkillInvalidation.js";
import { logger } from "@/logger.js";
import { startUserAction } from "@/lib/userActionTelemetry.js";
import { SettingsGroupCard, SettingsRow } from "@/settings/SettingsPageParts.js";
import { FileTreeHtmlOpenSetting } from "@/settings/FileTreeHtmlOpenSetting.js";
import { DefaultBrowserSettings } from "@/settings/ChromeExtensionBridgeSetting.js";
import { usePluginManagementStore } from "@/store/pluginManagementStore.js";
import { useSkillStore } from "@/store/skillStore.js";
import { clearBrowserRecentVisits } from "@/store/browserRecentVisitsStore.js";
import {
  formatImportSummary,
  importNeedsElevation,
  requiresElevatedChromeImport,
} from "./browserImportSummary.js";
import { WindowsChromeImportConsentDialog } from "./WindowsChromeImportConsentDialog.js";

export { requiresElevatedChromeImport } from "./browserImportSummary.js";

const OFFICIAL_BROWSER_USE_PLUGIN_ID = "browser-use@zcode-plugins-official";

/** Import/clear buttons require the desktop host AND both native browser-data bridge methods. */
export function isNativeBrowserDataActionsAvailable(
  platform:
    | Pick<IPlatformService, "importChromeBrowserData" | "clearEmbeddedBrowserData">
    | null
    | undefined,
  isDesktop: boolean,
): boolean {
  return (
    isDesktop &&
    typeof platform?.importChromeBrowserData === "function" &&
    typeof platform?.clearEmbeddedBrowserData === "function"
  );
}

interface ImportOutcome {
  result: ChromeBrowserDataImportResult;
  elevatedRequested: boolean;
}

function emptyImportFailureResult(): ChromeBrowserDataImportResult {
  return {
    success: false,
    cookies: { imported: 0, skipped: 0, failed: 0 },
    localStorage: { originsImported: 0, entriesImported: 0, originsSkipped: 0, originsFailed: 0 },
  };
}

interface BrowserSettingsSectionProps {
  isDesktop: boolean;
  /** 保留给既有调用方兼容；Chrome 导入入口不再按 Windows 隐藏。 */
  isWindowsDesktop?: boolean;
  workspacePath?: string | null;
  workspaceIdentity?: string;
  embeddedBrowserAllowInsecureCertificates?: boolean;
  onEmbeddedBrowserAllowInsecureCertificatesChange?: (enabled: boolean) => Promise<void>;
}

type BrowserDataOperation = "import" | "clear-cache" | "clear-all" | null;

function BrowserOperationButton({
  children,
  disabled,
  operation,
  pendingOperation,
  variant = "outline",
  onClick,
}: {
  children: ReactNode;
  disabled: boolean;
  operation: Exclude<BrowserDataOperation, null>;
  pendingOperation: BrowserDataOperation;
  variant?: "outline" | "destructive";
  onClick: () => void;
}) {
  const pending = pendingOperation === operation;
  return (
    <Button
      type="button"
      size="lg"
      variant={variant}
      disabled={disabled || pendingOperation !== null}
      onClick={onClick}
      className="min-w-24"
    >
      {pending ? <LoaderCircle className="size-4 animate-spin" aria-hidden="true" /> : null}
      {children}
    </Button>
  );
}

export function BrowserSettingsSection({
  isDesktop,
  workspacePath,
  workspaceIdentity,
  embeddedBrowserAllowInsecureCertificates = false,
  onEmbeddedBrowserAllowInsecureCertificatesChange,
}: BrowserSettingsSectionProps) {
  const { intl } = useWitCodeIntl();
  const platform = usePlatform();
  const { pluginManagementService, skillsService } = useServices();
  const browserUsePlugin = usePluginManagementStore((state) =>
    state.plugins.find((plugin) => plugin.id === OFFICIAL_BROWSER_USE_PLUGIN_ID),
  );
  const loading = usePluginManagementStore((state) => state.loading);
  const pluginError = usePluginManagementStore((state) => state.error);
  const togglingPluginId = usePluginManagementStore((state) => state.togglingPluginId);
  const initializePlugins = usePluginManagementStore((state) => state.initialize);
  const setPluginEnabled = usePluginManagementStore((state) => state.setEnabled);
  const refreshSkills = useSkillStore((state) => state.refresh);
  const skillStoreWorkspacePath = useSkillStore((state) => state.workspacePath);
  const skillStoreWorkspaceIdentity = useSkillStore((state) => state.workspaceIdentity);
  const [pendingOperation, setPendingOperation] = useState<BrowserDataOperation>(null);
  const [confirmClearAll, setConfirmClearAll] = useState(false);
  const [confirmElevatedImport, setConfirmElevatedImport] = useState(false);
  const [elevatedImportConsent, setElevatedImportConsent] = useState(false);
  const [confirmEnableInsecureCertificates, setConfirmEnableInsecureCertificates] = useState(false);
  const [insecureCertificatesSaving, setInsecureCertificatesSaving] = useState(false);
  const [lastImportOutcome, setLastImportOutcome] = useState<ImportOutcome | null>(null);
  const normalizedWorkspaceIdentity = workspaceIdentity?.trim() || null;
  const nativeActionsAvailable = isNativeBrowserDataActionsAvailable(platform, isDesktop);
  const certificatesSettingAvailable =
    typeof onEmbeddedBrowserAllowInsecureCertificatesChange === "function";

  useEffect(() => {
    if (!workspacePath) return;
    void initializePlugins({
      workspacePath,
      workspaceIdentity,
      pluginService: pluginManagementService,
    });
  }, [initializePlugins, pluginManagementService, workspaceIdentity, workspacePath]);

  const refreshAfterPluginChange = useCallback(async () => {
    await invalidateDeferredDraftSessionForSkillChange({
      workspacePath,
      workspaceIdentity: normalizedWorkspaceIdentity ?? undefined,
      reason: "settings-browser-use-plugin-enabled",
    });
    if (
      workspacePath &&
      skillStoreWorkspacePath === workspacePath &&
      skillStoreWorkspaceIdentity === normalizedWorkspaceIdentity
    ) {
      await refreshSkills(skillsService, normalizedWorkspaceIdentity ?? undefined);
    }
  }, [
    normalizedWorkspaceIdentity,
    refreshSkills,
    skillStoreWorkspaceIdentity,
    skillStoreWorkspacePath,
    skillsService,
    workspacePath,
  ]);

  const handleBrowserEnabledChange = useCallback(
    async (enabled: boolean) => {
      const trace = startUserAction({
        featureId: "settings.browser",
        action: "toggle_browser_use",
        trigger: "switch",
      });
      try {
        await setPluginEnabled(OFFICIAL_BROWSER_USE_PLUGIN_ID, enabled, pluginManagementService);
        const refreshedPlugin = usePluginManagementStore
          .getState()
          .plugins.find((plugin) => plugin.id === OFFICIAL_BROWSER_USE_PLUGIN_ID);
        if (refreshedPlugin?.enabled === enabled) {
          await refreshAfterPluginChange();
          toast(
            intl.formatMessage({
              id: enabled
                ? "settings.browser.control.enabledToast"
                : "settings.browser.control.disabledToast",
            }),
          );
        }
        trace.complete({
          resultSource: "platform_result",
          stateAfter: enabled ? "enabled" : "disabled",
        });
      } catch (error) {
        trace.fail({ failureStage: "plugin_update" });
        throw error;
      }
    },
    [intl, pluginManagementService, refreshAfterPluginChange, setPluginEnabled],
  );

  const runImport = useCallback(
    async (options?: ChromeBrowserDataImportOptions, closeElevationDialog = false) => {
      if (typeof platform.importChromeBrowserData !== "function") return;
      setPendingOperation("import");
      const elevatedRequested = options?.allowElevatedChromeDecryption === true;
      const trace = startUserAction({
        featureId: "settings.browser",
        action: "import_browser_data",
        trigger: "button",
      });
      try {
        const result =
          options === undefined
            ? await platform.importChromeBrowserData()
            : await platform.importChromeBrowserData(options);
        trace.complete({ resultSource: "platform_result" });
        setLastImportOutcome({ result, elevatedRequested });
        toast(formatImportSummary(result, intl.formatMessage, { elevatedRequested }), {
          durationMs: 5000,
        });
        if (
          !closeElevationDialog &&
          requiresElevatedChromeImport(result, { elevatedRequested })
        ) {
          setElevatedImportConsent(false);
          setConfirmElevatedImport(true);
        }
      } catch (error) {
        trace.fail({ failureStage: "browser_data_import" });
        logger.error("[browser-settings] 导入 Chrome 数据失败", {
          error: error instanceof Error ? error.message : String(error),
        });
        setLastImportOutcome({
          result: emptyImportFailureResult(),
          elevatedRequested,
        });
        toast(intl.formatMessage({ id: "settings.browser.import.failed" }));
      } finally {
        setPendingOperation(null);
        if (closeElevationDialog) {
          setConfirmElevatedImport(false);
          setElevatedImportConsent(false);
        }
      }
    },
    [intl, platform],
  );

  const handleImport = useCallback(() => {
    void runImport();
  }, [runImport]);

  const handleConfirmElevatedImport = useCallback(() => {
    if (!elevatedImportConsent || pendingOperation !== null) return;
    void runImport({ allowElevatedChromeDecryption: true }, true);
  }, [elevatedImportConsent, pendingOperation, runImport]);

  const handleOpenElevatedImport = useCallback(() => {
    if (pendingOperation !== null) return;
    setElevatedImportConsent(false);
    setConfirmElevatedImport(true);
  }, [pendingOperation]);

  const saveInsecureCertificates = useCallback(
    async (enabled: boolean) => {
      if (typeof onEmbeddedBrowserAllowInsecureCertificatesChange !== "function") {
        // 缺少保存能力时 fail-closed：不关闭确认框、不伪装成功，明确报错。
        logger.warn("[browser-settings] 未提供保存证书校验设置的回调，拒绝伪造保存成功", {
          enabled,
        });
        toast(intl.formatMessage({ id: "settings.browser.insecureCertificates.failed" }));
        return;
      }
      setInsecureCertificatesSaving(true);
      try {
        await onEmbeddedBrowserAllowInsecureCertificatesChange(enabled);
        setConfirmEnableInsecureCertificates(false);
      } catch (error) {
        logger.warn("[browser-settings] 保存证书校验设置失败", {
          error: error instanceof Error ? error.message : String(error),
        });
        toast(intl.formatMessage({ id: "settings.browser.insecureCertificates.failed" }));
      } finally {
        setInsecureCertificatesSaving(false);
      }
    },
    [intl, onEmbeddedBrowserAllowInsecureCertificatesChange],
  );

  const handleClear = useCallback(
    async (mode: "cache" | "all") => {
      if (typeof platform.clearEmbeddedBrowserData !== "function") return;
      setPendingOperation(mode === "cache" ? "clear-cache" : "clear-all");
      const trace = startUserAction({
        featureId: "settings.browser",
        action: mode === "cache" ? "clear_cache" : "clear_all_data",
        trigger: "button",
      });
      try {
        const result = await platform.clearEmbeddedBrowserData(mode);
        if (!result.success) {
          trace.fail({ failureStage: "browser_data_clear" });
          logger.warn("[browser-settings] 清理内置浏览器数据失败", {
            error: result.error,
            mode,
          });
          // 固定本地化失败消息：后端 error 文本可能含路径/控制字符或超长内容，只写入日志。
          toast(intl.formatMessage({ id: "settings.browser.clear.failed" }));
          return;
        }
        if (mode === "all") await clearBrowserRecentVisits();
        trace.complete({ resultSource: "platform_result" });
        toast(
          intl.formatMessage({
            id:
              mode === "cache"
                ? "settings.browser.clearCache.success"
                : "settings.browser.clearAll.success",
          }),
        );
      } catch (error) {
        trace.fail({ failureStage: "browser_data_clear" });
        logger.error("[browser-settings] 清理内置浏览器数据失败", {
          error: error instanceof Error ? error.message : String(error),
          mode,
        });
        toast(intl.formatMessage({ id: "settings.browser.clear.failed" }));
      } finally {
        setPendingOperation(null);
        setConfirmClearAll(false);
      }
    },
    [intl, platform],
  );

  const pluginTogglePending = togglingPluginId === OFFICIAL_BROWSER_USE_PLUGIN_ID;
  const pluginUnavailable = !workspacePath || loading || !browserUsePlugin;
  const operationDisabled = !nativeActionsAvailable;
  const lastImportOptions = {
    elevatedRequested: lastImportOutcome?.elevatedRequested === true,
  };
  const lastImportSummary = lastImportOutcome
    ? formatImportSummary(lastImportOutcome.result, intl.formatMessage, lastImportOptions)
    : null;
  const showElevatedRetry = lastImportOutcome
    ? importNeedsElevation(lastImportOutcome.result, lastImportOptions)
    : false;

  return (
    <div className="space-y-5">
      <section className="space-y-3">
        <SettingsGroupCard>
          <SettingsRow
            searchId="settings.browser.control.title"
            label={intl.formatMessage({ id: "settings.browser.control.title" })}
            description={intl.formatMessage({
              id: "settings.browser.control.description",
            })}
            control={
              <Switch
                aria-label={intl.formatMessage({
                  id: "settings.browser.control.title",
                })}
                checked={browserUsePlugin?.enabled === true}
                disabled={pluginUnavailable || pluginTogglePending}
                onCheckedChange={(checked) => void handleBrowserEnabledChange(checked)}
              />
            }
            detail={
              pluginError ? (
                <div className="text-ui-base text-destructive">{pluginError}</div>
              ) : undefined
            }
          />
          {isDesktop ? <DefaultBrowserSettings /> : null}
        </SettingsGroupCard>
      </section>

      {/* 文件树 HTML 打开方式只在桌面端有内置浏览器时有意义。 */}
      {isDesktop ? (
        <section className="space-y-3">
          <div className="text-ui-base font-medium text-foreground-subtle">
            {intl.formatMessage({ id: "settings.browser.open.section" })}
          </div>
          <SettingsGroupCard>
            <FileTreeHtmlOpenSetting />
          </SettingsGroupCard>
        </section>
      ) : null}

      {/* 证书策略只在桌面端有内置浏览器时可配；改动由 main 在启动时装到 Session，需重启生效。 */}
      {isDesktop ? (
        <section className="space-y-3">
          <div className="text-ui-base font-medium text-foreground-subtle">
            {intl.formatMessage({ id: "settings.browser.security.section" })}
          </div>
          <SettingsGroupCard>
            <SettingsRow
              searchId="settings.embeddedBrowserAllowInsecureCertificates"
              label={intl.formatMessage({
                id: "settings.embeddedBrowserAllowInsecureCertificates",
              })}
              description={intl.formatMessage({
                id: "settings.embeddedBrowserAllowInsecureCertificatesDescription",
              })}
              control={
                <Switch
                  aria-label={intl.formatMessage({
                    id: "settings.embeddedBrowserAllowInsecureCertificates",
                  })}
                  checked={embeddedBrowserAllowInsecureCertificates}
                  disabled={insecureCertificatesSaving || !certificatesSettingAvailable}
                  onCheckedChange={(checked) => {
                    if (!certificatesSettingAvailable) return;
                    if (checked === embeddedBrowserAllowInsecureCertificates) return;
                    if (checked) {
                      setConfirmEnableInsecureCertificates(true);
                      return;
                    }
                    void saveInsecureCertificates(false);
                  }}
                />
              }
              detail={
                !certificatesSettingAvailable || embeddedBrowserAllowInsecureCertificates ? (
                  <>
                    {!certificatesSettingAvailable ? (
                      <div className="text-ui-base text-foreground-subtle">
                        {intl.formatMessage({
                          id: "settings.browser.insecureCertificates.unavailable",
                        })}
                      </div>
                    ) : null}
                    {embeddedBrowserAllowInsecureCertificates ? (
                      <div
                        role="alert"
                        className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-ui-base text-destructive"
                      >
                        {intl.formatMessage({
                          id: "settings.browser.insecureCertificates.enabledWarning",
                        })}
                      </div>
                    ) : null}
                  </>
                ) : undefined
              }
            />
          </SettingsGroupCard>
        </section>
      ) : null}

      <section className="space-y-3">
        <div className="text-ui-base font-medium text-foreground-subtle">
          {intl.formatMessage({ id: "settings.browser.data.section" })}
        </div>
        {!nativeActionsAvailable ? (
          <div className="rounded-lg border border-border bg-surface px-4 py-3 text-ui-base text-foreground-subtle">
            {intl.formatMessage({
              id: isDesktop
                ? "settings.browser.data.unavailable"
                : "settings.browser.desktopOnly",
            })}
          </div>
        ) : null}
        <SettingsGroupCard>
          <SettingsRow
            searchId="settings.browser.import.title"
            label={intl.formatMessage({ id: "settings.browser.import.title" })}
            description={intl.formatMessage({
              id: "settings.browser.import.description",
            })}
            control={
              <BrowserOperationButton
                operation="import"
                pendingOperation={pendingOperation}
                disabled={operationDisabled}
                onClick={handleImport}
              >
                {intl.formatMessage({ id: "settings.browser.import.action" })}
              </BrowserOperationButton>
            }
            detail={
              lastImportOutcome && lastImportSummary ? (
                <div className="space-y-2">
                  <div
                    role={lastImportOutcome.result.success ? "status" : "alert"}
                    className={
                      lastImportOutcome.result.success
                        ? "text-ui-base text-foreground-subtle"
                        : "text-ui-base text-destructive"
                    }
                  >
                    {lastImportSummary}
                  </div>
                  {showElevatedRetry ? (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      disabled={pendingOperation !== null}
                      onClick={handleOpenElevatedImport}
                    >
                      {intl.formatMessage({
                        id: "settings.browser.import.adminRetryAction",
                      })}
                    </Button>
                  ) : null}
                </div>
              ) : undefined
            }
          />
          <SettingsRow
            searchId="settings.browser.clearCache.title"
            label={intl.formatMessage({
              id: "settings.browser.clearCache.title",
            })}
            description={intl.formatMessage({
              id: "settings.browser.clearCache.description",
            })}
            control={
              <BrowserOperationButton
                operation="clear-cache"
                pendingOperation={pendingOperation}
                disabled={operationDisabled}
                onClick={() => void handleClear("cache")}
              >
                {intl.formatMessage({
                  id: "settings.browser.clearCache.action",
                })}
              </BrowserOperationButton>
            }
          />
          <SettingsRow
            searchId="settings.browser.clearAll.title"
            label={intl.formatMessage({
              id: "settings.browser.clearAll.title",
            })}
            description={intl.formatMessage({
              id: "settings.browser.clearAll.description",
            })}
            control={
              <BrowserOperationButton
                operation="clear-all"
                pendingOperation={pendingOperation}
                disabled={operationDisabled}
                variant="destructive"
                onClick={() => setConfirmClearAll(true)}
              >
                {intl.formatMessage({ id: "settings.browser.clearAll.action" })}
              </BrowserOperationButton>
            }
          />
        </SettingsGroupCard>
      </section>

      <AlertDialog open={confirmClearAll} onOpenChange={setConfirmClearAll}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {intl.formatMessage({
                id: "settings.browser.clearAll.confirmTitle",
              })}
            </AlertDialogTitle>
            <AlertDialogDescription>
              {intl.formatMessage({
                id: "settings.browser.clearAll.confirmDescription",
              })}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={pendingOperation !== null}>
              {intl.formatMessage({ id: "common.cancel" })}
            </AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              disabled={pendingOperation !== null}
              onClick={(event) => {
                event.preventDefault();
                void handleClear("all");
              }}
            >
              {pendingOperation === "clear-all" ? (
                <LoaderCircle className="size-4 animate-spin" aria-hidden="true" />
              ) : null}
              {intl.formatMessage({
                id: "settings.browser.clearAll.confirmAction",
              })}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <WindowsChromeImportConsentDialog
        checked={elevatedImportConsent}
        importing={pendingOperation === "import"}
        open={confirmElevatedImport}
        onCheckedChange={setElevatedImportConsent}
        onConfirm={handleConfirmElevatedImport}
        onOpenChange={(open) => {
          if (pendingOperation !== null) return;
          setConfirmElevatedImport(open);
          if (!open) setElevatedImportConsent(false);
        }}
      />

      <AlertDialog
        open={confirmEnableInsecureCertificates}
        onOpenChange={(open) => {
          if (insecureCertificatesSaving) return;
          setConfirmEnableInsecureCertificates(open);
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {intl.formatMessage({
                id: "settings.browser.insecureCertificates.confirmTitle",
              })}
            </AlertDialogTitle>
            <AlertDialogDescription>
              {intl.formatMessage({
                id: "settings.browser.insecureCertificates.confirmDescription",
              })}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={insecureCertificatesSaving}>
              {intl.formatMessage({ id: "common.cancel" })}
            </AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              disabled={insecureCertificatesSaving}
              onClick={(event) => {
                event.preventDefault();
                void saveInsecureCertificates(true);
              }}
            >
              {insecureCertificatesSaving ? (
                <LoaderCircle className="size-4 animate-spin" aria-hidden="true" />
              ) : null}
              {intl.formatMessage({
                id: "settings.browser.insecureCertificates.confirmAction",
              })}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}
