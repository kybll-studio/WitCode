import {
  extractWebRemoteControlPairingCode,
  getStatusLabel,
  getStatusDetail,
  getStatusDotClassName,
  getWebRemoteControlRefreshState,
  getWebRemoteControlStatusTagLabel,
  getFailureDescription,
  isReusableWebRemoteControlSession,
  isSameWebRemoteControlTarget,
  isWebRemoteControlLoopbackOnly,
  resolveWebRemoteControlDialogStatusUpdate,
  toWebRemoteControlExpiryDate,
} from "@/web-remote-control/domain/presentation.js";
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import QRCode from "qrcode";
import type { BotProvider, WebRemoteControlStatus } from "@witcode/shared";
import {
  Bot as BotIcon,
  CopyIcon,
  FileDown,
  LoaderCircle,
  MonitorSmartphone,
  RefreshCw,
  Smartphone,
  TriangleAlertIcon,
  Unplug,
  XIcon,
} from "lucide-react";
import { BotsDialog } from "@/BotsDialog.js";
import { ProviderIcon } from "@/BotsDialog/shared.js";
import { Button } from "@/components/ui/button.js";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog.js";
import { toast } from "@/components/ui/toast.js";
import { useWitCodeStore } from "@/store/StoreProvider.js";
import { usePlatform } from "@/hooks/usePlatform.js";
import { useOAuth } from "@/hooks/useOAuth.js";
import { subscribeWebRemoteControlStatusChanged } from "@/hooks/useWebRemoteControlStatus.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { logger } from "@/logger.js";
import { getBotProviderRegionTagLabelId } from "@/botsUi.js";
import { ACCOUNT_LOGIN_HIDDEN } from "@/lib/accountLoginVisibility.js";

type RemoteControlBotProvider = Extract<BotProvider, "weixin" | "feishu" | "lark" | "telegram">;

const REMOTE_CONTROL_BOT_ENTRIES: Array<{
  provider: RemoteControlBotProvider;
}> = [
  { provider: "weixin" },
  { provider: "feishu" },
  { provider: "lark" },
  { provider: "telegram" },
];

function WebRemoteControlLoginButton({ onOpenChange }: { onOpenChange: (open: boolean) => void }) {
  const { intl } = useWitCodeIntl();
  const hasUser = useWitCodeStore((state) => Boolean(state.user));
  const requestLoginEntry = useWitCodeStore((state) => state.requestLoginEntry);
  const { activeProvider, loadingProviders, refreshProviders } = useOAuth();

  return (
    <Button
      type="button"
      data-testid="web-remote-control-login"
      className="enabled:cursor-pointer"
      disabled={loadingProviders}
      onClick={() => {
        // 远控401不清全局用户；必须指定当前渠道建立新登录尝试，避免统一入口把缓存用户当作成功。
        if (hasUser && !activeProvider) {
          toast(intl.formatMessage({ id: "login.oauth.loginFailure" }));
          void refreshProviders();
          return;
        }
        onOpenChange(false);
        requestLoginEntry(activeProvider ?? undefined, "app-login");
      }}
    >
      {intl.formatMessage({ id: "webRemoteControl.authRequired.login" })}
    </Button>
  );
}

export const WebRemoteControlDialog = memo(function WebRemoteControlDialogComponent({
  open,
  onOpenChange,
  workspacePath,
  workspaceIdentity,
  remoteSessionId,
  initialTaskId,
  initialStatus,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  workspacePath: string;
  workspaceIdentity?: string;
  remoteSessionId?: string;
  initialTaskId?: string;
  /** 可选初始状态，用于受控嵌入或渲染测试预置；默认 idle。 */
  initialStatus?: WebRemoteControlStatus;
}) {
  const platform = usePlatform();
  const { intl, locale } = useWitCodeIntl();
  const [status, setStatus] = useState<WebRemoteControlStatus>(
    initialStatus ?? {
      status: "idle",
    },
  );
  const [loading, setLoading] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [qrDataUrl, setQrDataUrl] = useState<string | null>(null);
  const [botsDialogOpen, setBotsDialogOpen] = useState(false);
  const [botEntryProvider, setBotEntryProvider] = useState<RemoteControlBotProvider | null>(null);
  const statusRef = useRef<WebRemoteControlStatus>(status);
  // start 失败写入的本地错误标记：轮询/事件返回 idle 时不能覆盖，直到用户再次操作/成功 start/关闭。
  const localStartErrorRef = useRef(false);
  const wasOpenRef = useRef(open);

  const commitStatus = useCallback((nextStatus: WebRemoteControlStatus) => {
    statusRef.current = nextStatus;
    setStatus(nextStatus);
  }, []);

  const statusLabel = useMemo(
    () => getStatusLabel(status, intl.formatMessage),
    [intl.formatMessage, status],
  );
  const statusDetail = useMemo(
    () => getStatusDetail(status, intl.formatMessage),
    [intl.formatMessage, status],
  );
  const failureDescription = useMemo(
    () => getFailureDescription(status.failure, intl.formatMessage),
    [intl.formatMessage, status.failure],
  );
  const statusTagLabel = useMemo(
    () => getWebRemoteControlStatusTagLabel(status, intl.formatMessage),
    [intl.formatMessage, status],
  );
  const statusDotClassName = getStatusDotClassName(status);
  const pairingCode = useMemo(
    () => extractWebRemoteControlPairingCode(status.connectUrl),
    [status.connectUrl],
  );
  const loopbackOnly = useMemo(
    () => isWebRemoteControlLoopbackOnly(status.connectUrl),
    [status.connectUrl],
  );
  const expiresAtDate = useMemo(
    () => toWebRemoteControlExpiryDate(status.expiresAt),
    [status.expiresAt],
  );
  const expiresAtLabel = useMemo(
    () =>
      expiresAtDate
        ? expiresAtDate.toLocaleString(locale, { dateStyle: "medium", timeStyle: "short" })
        : null,
    [expiresAtDate, locale],
  );
  const refreshState = getWebRemoteControlRefreshState(status, { loading, refreshing });
  const refreshDisabledHint = useMemo(() => {
    switch (refreshState.reason) {
      case "connected":
        return intl.formatMessage({ id: "webRemoteControl.refreshQr.disabled.connected" });
      case "inProgress":
        return intl.formatMessage({ id: "webRemoteControl.refreshQr.disabled.inProgress" });
      case "busy":
        return intl.formatMessage({ id: "webRemoteControl.refreshQr.disabled.busy" });
      case "unavailable":
        return intl.formatMessage({ id: "webRemoteControl.refreshQr.disabled.unavailable" });
      default:
        return undefined;
    }
  }, [intl, refreshState.reason]);
  const showRefreshHint =
    refreshState.disabled && refreshState.reason !== null && refreshState.reason !== "busy";

  useEffect(() => {
    if (!open) {
      return;
    }

    let cancelled = false;

    const syncWebRemoteControlStatus = async () => {
      setLoading(true);

      try {
        const currentStatus = await platform.getWebRemoteControlStatus();
        let nextStatus: WebRemoteControlStatus;
        if (
          currentStatus.status === "auth-required" ||
          isSameWebRemoteControlTarget(
            currentStatus,
            workspacePath,
            workspaceIdentity,
            remoteSessionId,
          ) ||
          isReusableWebRemoteControlSession(currentStatus)
        ) {
          nextStatus = currentStatus;
        } else {
          const startResult = await platform.startWebRemoteControl({
            workspacePath,
            workspaceIdentity,
            remoteSessionId,
            initialTaskId,
          });
          // 兼容仍可返回 cancelled 的平台实现；当前 Desktop 不再叠加原生确认。
          nextStatus = startResult.status === "cancelled" ? { status: "idle" } : startResult;
        }
        // Bugfix: 手机端默认主题已统一收敛到 dark，不再依赖二维码 URL 透传 theme。
        // 这里去掉启动参数里的 theme，避免桌面端主题无意义地参与远控链路。

        if (!cancelled) {
          localStartErrorRef.current = false;
          commitStatus(nextStatus);
          logger.info("[WebRemoteControlDialog] Web 远程控制状态已同步", {
            workspacePath,
            workspaceIdentity: workspaceIdentity ?? "none",
            remoteSessionId: remoteSessionId ?? "none",
            initialTaskId: initialTaskId ?? "none",
            status: nextStatus.status,
            sessionId: nextStatus.sessionId ?? "none",
          });
        }
      } catch (error) {
        const currentStatus = await platform.getWebRemoteControlStatus().catch(() => null);
        if (currentStatus?.status === "auth-required") {
          if (!cancelled) {
            localStartErrorRef.current = false;
            commitStatus(currentStatus);
          }
          return;
        }
        const message = error instanceof Error ? error.message : String(error);
        if (!cancelled) {
          localStartErrorRef.current = true;
          commitStatus({
            status: "error",
            workspacePath,
            remoteSessionId,
            error: message,
          });
          toast(intl.formatMessage({ id: "webRemoteControl.startFailed" }, { error: message }));
        }
        logger.error("[WebRemoteControlDialog] 启动 Web 远程控制失败", {
          workspacePath,
          workspaceIdentity: workspaceIdentity ?? "none",
          remoteSessionId: remoteSessionId ?? "none",
          initialTaskId: initialTaskId ?? "none",
          error: message,
        });
      } finally {
        if (!cancelled) {
          setLoading(false);
        }
      }
    };

    void syncWebRemoteControlStatus();

    return () => {
      cancelled = true;
    };
  }, [
    commitStatus,
    intl,
    open,
    platform,
    remoteSessionId,
    workspaceIdentity,
    workspacePath,
    initialTaskId,
  ]);

  useEffect(() => {
    if (wasOpenRef.current && !open) {
      // 关闭时清除本地 start 错误标记与残留状态，下次打开重新同步。
      localStartErrorRef.current = false;
      commitStatus({ status: "idle" });
    }
    wasOpenRef.current = open;
  }, [commitStatus, open]);

  useEffect(() => {
    if (!open) {
      return;
    }

    let cancelled = false;
    const target = { workspacePath, workspaceIdentity, remoteSessionId };

    const applyRemoteStatus = (nextStatus: WebRemoteControlStatus) => {
      if (cancelled) {
        return;
      }
      const currentStatus = statusRef.current;
      const update = resolveWebRemoteControlDialogStatusUpdate(currentStatus, nextStatus, target, {
        preserveLocalError: localStartErrorRef.current,
      });
      if (update.clearLocalError) {
        localStartErrorRef.current = false;
      }
      if (update.status !== currentStatus) {
        statusRef.current = update.status;
        setStatus(update.status);
      }
    };

    const pollWebRemoteControlStatus = async () => {
      try {
        const nextStatus = await platform.getWebRemoteControlStatus();
        applyRemoteStatus(nextStatus);
      } catch {
        // Bugfix: Web 远程控制的状态变化发生在 main / relay 侧，
        // 如果弹层只在打开时同步一次，状态会长期停在“等待连接”。
        // 这里用轻量轮询补齐状态刷新；单次失败时静默忽略，避免打断用户操作。
      }
    };

    // 事件推送优先驱动 UI；旧平台没有该订阅或订阅失败时保留轮询兜底。
    const disposeStatusChanged = subscribeWebRemoteControlStatusChanged(platform, applyRemoteStatus);
    const intervalId = window.setInterval(() => {
      void pollWebRemoteControlStatus();
    }, 1000);

    return () => {
      cancelled = true;
      disposeStatusChanged();
      window.clearInterval(intervalId);
    };
  }, [open, platform, remoteSessionId, workspaceIdentity, workspacePath]);

  useEffect(() => {
    if (!status.qrUrl) {
      setQrDataUrl(null);
      return;
    }

    let cancelled = false;
    setQrDataUrl(null);

    void QRCode.toDataURL(status.qrUrl, {
      margin: 1,
      width: 320,
    })
      .then((dataUrl: string) => {
        if (!cancelled) {
          setQrDataUrl(dataUrl);
        }
      })
      .catch((error: unknown) => {
        const message = error instanceof Error ? error.message : String(error);
        logger.error("[WebRemoteControlDialog] 生成二维码失败", message);
      });

    return () => {
      cancelled = true;
    };
  }, [status.qrUrl]);

  const handleCopyLink = async () => {
    if (!status.connectUrl) {
      return;
    }

    try {
      await navigator.clipboard.writeText(status.connectUrl);
      toast(intl.formatMessage({ id: "webRemoteControl.copyLink.copied" }));
      logger.info("[WebRemoteControlDialog] 已复制 Web 远程控制链接", {
        workspacePath,
        remoteSessionId: remoteSessionId ?? "none",
        sessionId: status.sessionId ?? "none",
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      toast(intl.formatMessage({ id: "webRemoteControl.copyLinkFailed" }, { error: message }));
      logger.error("[WebRemoteControlDialog] 复制 Web 远程控制链接失败", message);
    }
  };

  const handleCopyPairingCode = async () => {
    if (!pairingCode) {
      return;
    }

    try {
      await navigator.clipboard.writeText(pairingCode);
      toast(intl.formatMessage({ id: "webRemoteControl.pairingCode.copied" }));
      // 安全：日志不记录配对码内容。
      logger.info("[WebRemoteControlDialog] 已复制配对码", {
        workspacePath,
        remoteSessionId: remoteSessionId ?? "none",
        sessionId: status.sessionId ?? "none",
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      toast(intl.formatMessage({ id: "webRemoteControl.pairingCode.copyFailed" }, { error: message }));
      logger.error("[WebRemoteControlDialog] 复制配对码失败", message);
    }
  };

  const handleStop = async () => {
    setLoading(true);
    try {
      await platform.stopWebRemoteControl();
      localStartErrorRef.current = false;
      commitStatus({ status: "idle" });
      onOpenChange(false);
      toast(intl.formatMessage({ id: "webRemoteControl.stopSuccess" }));
      logger.info("[WebRemoteControlDialog] 已关闭 Web 远程控制", {
        workspacePath,
        remoteSessionId: remoteSessionId ?? "none",
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      toast(intl.formatMessage({ id: "webRemoteControl.stopFailed" }, { error: message }));
      logger.error("[WebRemoteControlDialog] 关闭 Web 远程控制失败", message);
    } finally {
      setLoading(false);
    }
  };

  // 刷新二维码/配对码 = stop + start：吊销旧配对码并生成新会话；移动端已连接时禁用。
  const handleRefreshQr = async () => {
    if (refreshState.disabled) {
      return;
    }
    // 用户再次操作，清除上一次 start 失败的本地错误标记。
    localStartErrorRef.current = false;
    setRefreshing(true);
    logger.info("[WebRemoteControlDialog] 刷新 Web 远程控制二维码", {
      workspacePath,
      remoteSessionId: remoteSessionId ?? "none",
      sessionId: status.sessionId ?? "none",
    });
    try {
      try {
        await platform.stopWebRemoteControl();
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        toast(intl.formatMessage({ id: "webRemoteControl.stopFailed" }, { error: message }));
        logger.error("[WebRemoteControlDialog] 刷新前关闭 Web 远程控制失败", message);
        return;
      }

      try {
        const startResult = await platform.startWebRemoteControl({
          workspacePath,
          workspaceIdentity,
          remoteSessionId,
          initialTaskId,
        });
        const nextStatus =
          startResult.status === "cancelled" ? ({ status: "idle" } as const) : startResult;
        localStartErrorRef.current = false;
        commitStatus(nextStatus);
        toast(intl.formatMessage({ id: "webRemoteControl.refreshQr.success" }));
        logger.info("[WebRemoteControlDialog] 已刷新 Web 远程控制二维码", {
          workspacePath,
          remoteSessionId: remoteSessionId ?? "none",
          sessionId: nextStatus.status === "idle" ? "none" : (nextStatus.sessionId ?? "none"),
        });
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        const currentStatus = await platform.getWebRemoteControlStatus().catch(() => null);
        if (currentStatus?.status === "auth-required") {
          localStartErrorRef.current = false;
          commitStatus(currentStatus);
        } else {
          localStartErrorRef.current = true;
          commitStatus({
            status: "error",
            workspacePath,
            remoteSessionId,
            error: message,
          });
        }
        toast(intl.formatMessage({ id: "webRemoteControl.refreshQr.failed" }, { error: message }));
        logger.error("[WebRemoteControlDialog] 刷新 Web 远程控制二维码失败", {
          workspacePath,
          remoteSessionId: remoteSessionId ?? "none",
          error: message,
        });
      }
    } finally {
      setRefreshing(false);
    }
  };

  const handleDialogOpenChange = (nextOpen: boolean) => {
    logger.info("[WebRemoteControlDialog] 弹层开关状态变化", {
      workspacePath,
      remoteSessionId: remoteSessionId ?? "none",
      nextOpen,
    });
    onOpenChange(nextOpen);
  };

  const handleDismiss = () => {
    logger.info("[WebRemoteControlDialog] 用户点击右上角关闭按钮", {
      workspacePath,
      remoteSessionId: remoteSessionId ?? "none",
      sessionId: status.sessionId ?? "none",
      status: status.status,
    });
    handleDialogOpenChange(false);
  };

  const handleOpenBotEntry = (provider: RemoteControlBotProvider) => {
    // 隐藏账号登录期间 Bot 渠道配置依赖账号登录，入口不展示；这里兜底避免未来误触。
    if (ACCOUNT_LOGIN_HIDDEN) return;
    setBotEntryProvider(provider);
    setBotsDialogOpen(true);
    logger.info("[WebRemoteControlDialog] 打开 Bot Channel 配置入口", {
      workspacePath,
      workspaceIdentity: workspaceIdentity ?? "none",
      provider,
    });
  };

  const handleOpenBotsDialog = () => {
    if (ACCOUNT_LOGIN_HIDDEN) return;
    setBotEntryProvider(null);
    setBotsDialogOpen(true);
    logger.info("[WebRemoteControlDialog] 打开 Bots 总配置入口", {
      workspacePath,
      workspaceIdentity: workspaceIdentity ?? "none",
    });
  };

  return (
    <>
      <Dialog open={open} onOpenChange={handleDialogOpenChange}>
        <DialogContent
          showCloseButton={false}
          // Bugfix: Mobile Remote Control 弹窗之前比 Remote Connect 更宽也更贴近窗口边缘，
          // 启动二维码和 Bot Channel 内容时会显得层级不一致。这里复用 Remote Connect 的外层尺寸，
          // 但不强制撑满高度；远控内容比 Remote Connect 少，内容自适应能避免窗口显得空。
          className="max-h-[calc(100vh-6rem)] max-w-4xl gap-0 overflow-hidden rounded-2xl p-0"
        >
          <Button
            type="button"
            variant="ghost"
            size="icon-sm"
            // Bugfix: 这个弹窗会贴近桌面窗口顶部显示，默认 close 在 Electron drag 区里容易点不中。
            // 这里改成显式点击关闭，并把按钮本身标成 no-drag，保证右上角关闭动作能稳定命中。
            // Bugfix: 远控弹层内可点击控件之前没有显式 pointer cursor，桌面端 hover 时不像可操作元素。
            // 这里仅给启用态补手指指针，禁用态仍沿用 Button 的 disabled 交互语义。
            className="absolute top-2 right-2 enabled:cursor-pointer [app-region:no-drag]"
            onClick={handleDismiss}
          >
            <XIcon />
            <span className="sr-only">Close</span>
          </Button>
          <div
            data-testid="web-remote-control-dialog-scroll"
            className="max-h-[calc(100vh-6rem)] min-h-0 overflow-y-auto p-5"
          >
            <DialogHeader className="space-y-2 pr-8">
              <div className="flex items-center gap-2">
                <div className="flex size-10 items-center justify-center rounded-lg border border-border bg-surface text-primary">
                  <MonitorSmartphone className="size-5" />
                </div>
                <div className="space-y-1">
                  <DialogTitle>{intl.formatMessage({ id: "webRemoteControl.title" })}</DialogTitle>
                  <DialogDescription>
                    {intl.formatMessage({
                      id: loopbackOnly
                        ? "webRemoteControl.description.loopback"
                        : "webRemoteControl.description",
                    })}
                  </DialogDescription>
                </div>
              </div>
            </DialogHeader>

            <div
              data-testid="web-remote-control-main-grid"
              className="mt-5 grid gap-4 md:grid-cols-[minmax(0,1.45fr)_minmax(300px,1fr)]"
            >
              <section
                data-testid="web-remote-control-scan-card"
                className="flex min-h-[360px] flex-col rounded-xl border border-border bg-card p-4"
              >
                {status.status === "auth-required" ? (
                  <div
                    data-testid="web-remote-control-auth-required"
                    className="flex flex-1 flex-col items-center justify-center gap-4 px-4 py-6 text-center"
                  >
                    <MonitorSmartphone className="size-8 text-foreground-subtle" />
                    <div className="space-y-2">
                      <h3 className="text-ui-base font-medium text-foreground">
                        {intl.formatMessage({ id: "webRemoteControl.authRequired.title" })}
                      </h3>
                      <p className="text-ui-base/relaxed text-foreground-subtle">
                        {intl.formatMessage({ id: "webRemoteControl.authRequired.description" })}
                      </p>
                      {ACCOUNT_LOGIN_HIDDEN ? (
                        <p
                          data-testid="web-remote-control-auth-required-local-only"
                          className="text-ui-base/relaxed text-foreground-subtle"
                        >
                          {intl.formatMessage({
                            id: "webRemoteControl.authRequired.localOnlyNotice",
                          })}
                        </p>
                      ) : null}
                    </div>
                    {ACCOUNT_LOGIN_HIDDEN ? (
                      <Button
                        type="button"
                        size="lg"
                        variant="outline"
                        data-testid="web-remote-control-auth-required-close"
                        className="enabled:cursor-pointer"
                        onClick={() => onOpenChange(false)}
                      >
                        {intl.formatMessage({ id: "common.close" })}
                      </Button>
                    ) : (
                      <WebRemoteControlLoginButton onOpenChange={onOpenChange} />
                    )}
                  </div>
                ) : (
                  <>
                    <div className="mb-4 flex items-start gap-2">
                      <Smartphone className="mt-0.5 size-4 shrink-0 text-foreground-subtle" />
                      <div className="min-w-0 space-y-1">
                        <div className="text-ui-base font-medium text-foreground">
                          {intl.formatMessage({
                            id: "webRemoteControl.mobileQr.title",
                          })}
                        </div>
                        {!loopbackOnly ? (
                          <p className="text-ui-base/relaxed text-foreground-subtle">
                            {intl.formatMessage({
                              id: "webRemoteControl.mobileQr.description",
                            })}
                          </p>
                        ) : null}
                      </div>
                    </div>
                    {loopbackOnly ? (
                      <div
                        data-testid="web-remote-control-loopback-notice"
                        role="note"
                        className="mb-3 flex items-start gap-2 rounded-lg border border-warning/30 bg-warning/10 px-3 py-2 text-ui-base/relaxed text-foreground"
                      >
                        <TriangleAlertIcon className="mt-0.5 size-4 shrink-0 text-warning" />
                        <span>
                          {intl.formatMessage({ id: "webRemoteControl.loopbackNotice" })}
                        </span>
                      </div>
                    ) : null}
                    <div
                      data-testid="web-remote-control-connection-card"
                      className="mb-3 rounded-lg bg-surface px-3 py-2"
                    >
                      <div className="flex flex-wrap items-center justify-between gap-3">
                        <div className="min-w-0 flex-1 space-y-1">
                          <div className="flex min-w-0 items-center gap-2">
                            <div className="text-ui-base font-medium text-foreground">
                              {statusLabel}
                            </div>
                            <div className="flex min-w-0 items-center gap-1.5 rounded-full bg-card px-2 py-0.5 text-ui-xs font-medium text-foreground-subtle">
                              <span
                                className={`size-1.5 shrink-0 rounded-full ${statusDotClassName}`}
                              />
                              <span className="truncate">{statusTagLabel}</span>
                            </div>
                          </div>
                          <div className="text-ui-base/relaxed text-foreground-subtle">
                            {statusDetail}
                          </div>
                        </div>
                        <div className="flex shrink-0 flex-wrap items-center justify-end gap-2">
                          {status.mobileConnected ? (
                            <Button
                              type="button"
                              variant="outline"
                              size="default"
                              data-testid="web-remote-control-pull-mobile-logs"
                              className="shrink-0 gap-2"
                              disabled
                              title={intl.formatMessage({
                                id: "webRemoteControl.pullMobileLogsUnavailable",
                              })}
                            >
                              <FileDown className="size-3.5" />
                              {intl.formatMessage({ id: "webRemoteControl.pullMobileLogs" })}
                            </Button>
                          ) : null}
                          <Button
                            type="button"
                            variant="outline"
                            size="default"
                            data-testid="web-remote-control-refresh-qr"
                            className="shrink-0 gap-2 enabled:cursor-pointer"
                            onClick={() => void handleRefreshQr()}
                            disabled={refreshState.disabled}
                            title={refreshDisabledHint}
                          >
                            {refreshing ? (
                              <LoaderCircle className="size-3.5 animate-spin" />
                            ) : (
                              <RefreshCw className="size-3.5" />
                            )}
                            {intl.formatMessage({
                              id: refreshing
                                ? "webRemoteControl.refreshQr.refreshing"
                                : "webRemoteControl.refreshQr",
                            })}
                          </Button>
                          {loading ? (
                            <LoaderCircle className="size-4 animate-spin text-foreground-subtle" />
                          ) : (
                            <Button
                              type="button"
                              variant="outline"
                              size="default"
                              data-testid="web-remote-control-stop"
                              className="shrink-0 gap-2 enabled:cursor-pointer"
                              onClick={() => void handleStop()}
                              disabled={status.status === "idle" || refreshing}
                            >
                              <Unplug className="size-3.5" />
                              {intl.formatMessage({ id: "webRemoteControl.stop" })}
                            </Button>
                          )}
                        </div>
                      </div>
                      {showRefreshHint && refreshDisabledHint ? (
                        <p
                          data-testid="web-remote-control-refresh-hint"
                          className="mt-2 text-ui-xs/relaxed text-foreground-subtle"
                        >
                          {refreshDisabledHint}
                        </p>
                      ) : null}
                      {status.mobileConnected ? (
                        <p
                          data-testid="web-remote-control-pull-mobile-logs-unavailable"
                          className="mt-2 text-ui-xs/relaxed text-foreground-subtle"
                        >
                          {intl.formatMessage({ id: "webRemoteControl.pullMobileLogsUnavailable" })}
                        </p>
                      ) : null}
                      {failureDescription ? (
                        <div className="mt-3 rounded-lg border border-destructive/20 bg-destructive/5 px-3 py-2 text-ui-base/relaxed text-destructive">
                          <p>{failureDescription}</p>
                          {status.failure?.message &&
                          status.failure.message !== failureDescription ? (
                            <p className="mt-1 text-ui-xs/relaxed opacity-80">
                              {status.failure.message}
                            </p>
                          ) : null}
                        </div>
                      ) : status.error ? (
                        <p className="mt-3 text-ui-base/relaxed text-destructive">{status.error}</p>
                      ) : null}
                      <div
                        data-testid="web-remote-control-connection-details"
                        className="mt-3 space-y-3 border-t border-border pt-3"
                      >
                        {status.connectUrl ? (
                          <div
                            data-testid="web-remote-control-pairing-code"
                            className="space-y-1"
                          >
                            <div className="flex flex-wrap items-center gap-2">
                              <span className="text-ui-base font-medium text-foreground">
                                {intl.formatMessage({
                                  id: "webRemoteControl.pairingCode.label",
                                })}
                              </span>
                              {pairingCode ? (
                                <>
                                  <code
                                    data-testid="web-remote-control-pair-code"
                                    className="select-all rounded bg-card px-2 py-0.5 font-mono text-ui-base text-foreground"
                                  >
                                    {pairingCode}
                                  </code>
                                  <Button
                                    type="button"
                                    variant="outline"
                                    size="default"
                                    data-testid="web-remote-control-copy-pair-code"
                                    className="shrink-0 gap-2 enabled:cursor-pointer"
                                    onClick={() => void handleCopyPairingCode()}
                                    disabled={loading || refreshing}
                                  >
                                    <CopyIcon className="size-3.5" />
                                    {intl.formatMessage({
                                      id: "webRemoteControl.pairingCode.copy",
                                    })}
                                  </Button>
                                </>
                              ) : (
                                <span
                                  data-testid="web-remote-control-pair-code-unavailable"
                                  className="text-ui-base/relaxed text-foreground-subtle"
                                >
                                  {intl.formatMessage({
                                    id: "webRemoteControl.pairingCode.unavailable",
                                  })}
                                </span>
                              )}
                            </div>
                            <p className="text-ui-xs/relaxed text-foreground-subtle">
                              {intl.formatMessage({
                                id: "webRemoteControl.pairingCode.hint",
                              })}
                            </p>
                          </div>
                        ) : null}
                        <div
                          data-testid="web-remote-control-copy-link-row"
                          className="flex min-h-10 flex-wrap items-center gap-3"
                        >
                          <div className="min-w-48 flex-1 space-y-1">
                            <div className="text-ui-base font-medium text-foreground">
                              {intl.formatMessage({ id: "webRemoteControl.linkLabel" })}
                            </div>
                            {status.connectUrl ? (
                              <>
                                <div
                                  data-testid="web-remote-control-link-text"
                                  className="break-all font-mono text-ui-xs/relaxed text-foreground-subtle select-all"
                                >
                                  {status.connectUrl}
                                </div>
                                <div className="text-ui-base/relaxed text-foreground-subtle">
                                  {intl.formatMessage({
                                    id: loopbackOnly
                                      ? "webRemoteControl.copyLink.loopbackDescription"
                                      : "webRemoteControl.copyLink.description",
                                  })}
                                </div>
                              </>
                            ) : (
                              <div className="text-ui-base/relaxed text-foreground-subtle">
                                {intl.formatMessage({ id: "webRemoteControl.linkPending" })}
                              </div>
                            )}
                          </div>
                          <Button
                            type="button"
                            variant="outline"
                            size="default"
                            data-testid="web-remote-control-copy-link"
                            className="shrink-0 gap-2 enabled:cursor-pointer"
                            onClick={() => void handleCopyLink()}
                            disabled={!status.connectUrl || loading || refreshing}
                          >
                            <CopyIcon className="size-3.5" />
                            {intl.formatMessage({ id: "webRemoteControl.copyLink" })}
                          </Button>
                        </div>
                        {expiresAtLabel ? (
                          <div
                            data-testid="web-remote-control-session-expiry"
                            className="space-y-0.5 border-t border-border pt-2 text-ui-xs/relaxed text-foreground-subtle"
                          >
                            <div>
                              {intl.formatMessage(
                                { id: "webRemoteControl.sessionExpiry.label" },
                                { time: expiresAtLabel },
                              )}
                            </div>
                            <div>
                              {intl.formatMessage({ id: "webRemoteControl.sessionExpiry.hint" })}
                            </div>
                          </div>
                        ) : null}
                      </div>
                    </div>
                    <div className="flex min-h-0 flex-1 items-center justify-center rounded-xl border border-dashed border-border bg-background-alt p-4">
                      {qrDataUrl ? (
                        <img
                          src={qrDataUrl}
                          alt={intl.formatMessage({ id: "webRemoteControl.qrAlt" })}
                          className="size-64 max-w-full rounded-lg bg-white p-3"
                        />
                      ) : status.status === "error" && !loading ? (
                        <div
                          data-testid="web-remote-control-qr-unavailable"
                          className="flex flex-col items-center gap-3 text-center text-ui-base text-foreground-subtle"
                        >
                          <span>
                            {intl.formatMessage({
                              id: "webRemoteControl.qrUnavailable",
                            })}
                          </span>
                        </div>
                      ) : (
                        <div className="flex flex-col items-center gap-3 text-center text-ui-base text-foreground-subtle">
                          <LoaderCircle className="size-5 animate-spin" />
                          <span>
                            {intl.formatMessage({
                              id: "webRemoteControl.generating",
                            })}
                          </span>
                        </div>
                      )}
                    </div>
                  </>
                )}
              </section>

              <section className="flex min-h-[360px] flex-col rounded-xl border border-border bg-card p-4">
                <div className="mb-4 flex items-start gap-2">
                  <BotIcon className="mt-0.5 size-4 shrink-0 text-foreground-subtle" />
                  <div className="min-w-0 space-y-1">
                    <div className="text-ui-base font-medium text-foreground">
                      {intl.formatMessage({
                        id: "webRemoteControl.botChannel.title",
                      })}
                    </div>
                    <p className="text-ui-base/relaxed text-foreground-subtle">
                      {intl.formatMessage({
                        id: "webRemoteControl.botChannel.description",
                      })}
                    </p>
                  </div>
                </div>
                {ACCOUNT_LOGIN_HIDDEN ? (
                  // 隐藏账号登录期间 Bot 渠道配置依赖账号登录，不再渲染可点击入口。
                  <p
                    data-testid="web-remote-control-bot-channel-local-only"
                    className="text-ui-base/relaxed text-foreground-subtle"
                  >
                    {intl.formatMessage({ id: "webRemoteControl.botChannel.localOnlyNotice" })}
                  </p>
                ) : (
                  <>
                    <div className="grid min-h-0 flex-1 gap-3">
                      {REMOTE_CONTROL_BOT_ENTRIES.map((entry) => {
                        const regionTagLabelId = getBotProviderRegionTagLabelId(entry.provider);

                        return (
                          <button
                            key={entry.provider}
                            type="button"
                            className="flex min-h-0 cursor-pointer items-start gap-3 rounded-lg border border-transparent bg-surface px-3 py-3 text-left transition-colors hover:border-input-border-focused hover:bg-surface-hover focus-visible:border-input-border-focused"
                            onClick={() => handleOpenBotEntry(entry.provider)}
                          >
                            {/* Bugfix: 远控 Bot Channel 入口原来用通用 lucide 图标，用户无法一眼区分微信、飞书和 Telegram。
                                这里直接复用 BotsDialog 的渠道 logo，不再额外包裹容器，保证品牌图标本身作为视觉识别。 */}
                            <ProviderIcon provider={entry.provider} className="size-12 shrink-0" />
                            <span className="min-w-0 flex-1 space-y-1">
                              <span className="flex min-w-0 items-center gap-1.5 text-ui-base font-medium text-foreground">
                                <span className="min-w-0 truncate">
                                  {intl.formatMessage({
                                    id: `webRemoteControl.botChannel.${entry.provider}.title`,
                                  })}
                                </span>
                                {regionTagLabelId ? (
                                  <span className="inline-flex h-5 shrink-0 items-center rounded-full border border-border px-2 text-ui-xs font-medium leading-none text-foreground-subtle">
                                    {intl.formatMessage({ id: regionTagLabelId })}
                                  </span>
                                ) : null}
                              </span>
                              <span className="block text-ui-base/relaxed text-foreground-subtle">
                                {intl.formatMessage({
                                  id: `webRemoteControl.botChannel.${entry.provider}.description`,
                                })}
                              </span>
                              <span className="block text-ui-base font-medium text-primary">
                                {intl.formatMessage({
                                  id: "webRemoteControl.botChannel.configure",
                                })}
                              </span>
                            </span>
                          </button>
                        );
                      })}
                    </div>
                    <div className="mt-3">
                      <Button
                        type="button"
                        variant="outline"
                        size="lg"
                        data-testid="web-remote-control-open-bots"
                        className="w-full justify-center gap-2 enabled:cursor-pointer"
                        onClick={handleOpenBotsDialog}
                      >
                        <BotIcon className="size-3.5" />
                        {intl.formatMessage({
                          id: "webRemoteControl.botChannel.manageBots",
                        })}
                      </Button>
                    </div>
                  </>
                )}
              </section>
            </div>
          </div>
        </DialogContent>
      </Dialog>
      <BotsDialog
        open={botsDialogOpen}
        onOpenChange={setBotsDialogOpen}
        entryProvider={botEntryProvider}
      />
    </>
  );
});
