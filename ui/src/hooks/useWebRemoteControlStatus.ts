import { useEffect, useRef, useState } from "react";
import type { IPlatformService, WebRemoteControlStatus } from "@witcode/shared";
import { useOptionalPlatform } from "@/hooks/usePlatform.js";
import { isWebRemoteControlStatusPayload } from "@/web-remote-control/domain/presentation.js";
import { logger } from "@/logger.js";

type WebRemoteControlStatusEventPlatform = Pick<
  IPlatformService,
  "onWebRemoteControlStatusChanged"
>;

/**
 * 订阅平台推送的 Web 远程控制状态变化（`onWebRemoteControlStatusChanged`）。
 *
 * fail-safe：旧平台没有该订阅、订阅调用抛错、disposer 缺失或事件 payload 畸形时都不抛错，
 * 调用方必须保留轮询兜底；事件 handler 抛错不会影响后续事件与订阅释放。
 */
export function subscribeWebRemoteControlStatusChanged(
  platform: WebRemoteControlStatusEventPlatform | null | undefined,
  handler: (status: WebRemoteControlStatus) => void,
): () => void {
  let subscribe: unknown;
  try {
    subscribe = platform?.onWebRemoteControlStatusChanged;
  } catch {
    subscribe = undefined;
  }
  if (typeof subscribe !== "function") {
    return () => {};
  }

  let disposeRaw: unknown;
  try {
    disposeRaw = subscribe((nextStatus: unknown) => {
      if (!isWebRemoteControlStatusPayload(nextStatus)) {
        logger.warn("[useWebRemoteControlStatus] 忽略畸形的 Web 远程控制状态事件", {
          payloadType: typeof nextStatus,
        });
        return;
      }
      try {
        handler(nextStatus);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        logger.error("[useWebRemoteControlStatus] 处理 Web 远程控制状态事件失败", {
          error: message,
        });
      }
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    logger.error("[useWebRemoteControlStatus] 订阅 Web 远程控制状态事件失败，继续使用轮询兜底", {
      error: message,
    });
    return () => {};
  }

  if (typeof disposeRaw !== "function") {
    return () => {};
  }

  let disposed = false;
  return () => {
    if (disposed) {
      return;
    }
    disposed = true;
    try {
      disposeRaw();
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      logger.error("[useWebRemoteControlStatus] 释放 Web 远程控制状态订阅失败", {
        error: message,
      });
    }
  };
}

function isSameWebRemoteControlStatus(
  left: WebRemoteControlStatus,
  right: WebRemoteControlStatus,
): boolean {
  return (
    left.status === right.status &&
    left.sessionId === right.sessionId &&
    left.windowControlSessionId === right.windowControlSessionId &&
    left.mobileConnected === right.mobileConnected &&
    left.mobileViewState?.activeWorkspaceKey === right.mobileViewState?.activeWorkspaceKey &&
    left.mobileViewState?.activeTaskId === right.mobileViewState?.activeTaskId &&
    left.mobileViewState?.updatedAt === right.mobileViewState?.updatedAt &&
    left.mobileTaskView?.taskId === right.mobileTaskView?.taskId &&
    left.mobileTaskView?.workspacePath === right.mobileTaskView?.workspacePath &&
    left.mobileTaskView?.workspaceIdentity === right.mobileTaskView?.workspaceIdentity &&
    left.mobileTaskView?.remoteSessionId === right.mobileTaskView?.remoteSessionId &&
    left.mobileDeviceInfo?.updatedAt === right.mobileDeviceInfo?.updatedAt &&
    left.mobileDeviceInfo?.userAgent === right.mobileDeviceInfo?.userAgent &&
    left.mobileDeviceInfo?.viewport?.width === right.mobileDeviceInfo?.viewport?.width &&
    left.mobileDeviceInfo?.viewport?.height === right.mobileDeviceInfo?.viewport?.height &&
    left.error === right.error &&
    left.failure?.reason === right.failure?.reason &&
    left.failure?.message === right.failure?.message
  );
}

export function useWebRemoteControlStatus({
  enabled = true,
  intervalMs = 1000,
}: {
  enabled?: boolean;
  intervalMs?: number;
} = {}): WebRemoteControlStatus {
  const platform = useOptionalPlatform();
  const [status, setStatus] = useState<WebRemoteControlStatus>({
    status: "idle",
  });
  const publishedStatusRef = useRef(status);

  useEffect(() => {
    let disposed = false;

    const applyStatus = (nextStatus: WebRemoteControlStatus) => {
      if (disposed || isSameWebRemoteControlStatus(publishedStatusRef.current, nextStatus)) {
        return;
      }
      // 相同值的 updater 虽不触发 render，仍会留在 React pending 队列；空闲轮询会持续累积。
      // 入队前比较最后发布值，并立即推进它，保证同一批事件 A→B→A 不被旧 render 值误过滤。
      publishedStatusRef.current = nextStatus;
      setStatus(nextStatus);
    };

    if (!enabled || !platform) {
      applyStatus({ status: "idle" });
      return;
    }

    const syncStatus = async () => {
      try {
        const nextStatus = await platform.getWebRemoteControlStatus();
        applyStatus(nextStatus);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        // Bugfix: 远控连接状态来自 main/relay，桌面 UI 必须轮询才能感知手机打开的 task。
        // 轮询失败属于高频诊断信息，只走 debug，避免生产日志随刷新频率增长。
        logger.debug("[useWebRemoteControlStatus] 同步 Web 远程控制状态失败", {
          error: message,
        });
      }
    };

    void syncStatus();
    // 优先消费事件推送；旧平台不支持订阅、订阅失败或事件畸形时 helper 安全降级，轮询保留兜底。
    const disposeStatusChanged = subscribeWebRemoteControlStatusChanged(platform, applyStatus);
    const intervalId = window.setInterval(() => {
      void syncStatus();
    }, intervalMs);

    return () => {
      disposed = true;
      disposeStatusChanged();
      window.clearInterval(intervalId);
    };
  }, [enabled, intervalMs, platform]);

  return status;
}
