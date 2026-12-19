import { createRoot, type Root } from "react-dom/client";
import { AppErrorBoundary, ResourceManagerApp, WitCodeIntlProvider } from "@witcode/ui";
import type {
  IPlatformService,
  NetworkCaptureBridge,
  NetworkCaptureSnapshot,
  ResourceUsageSnapshot,
  StorageCleanRequest,
  StorageCleanResult,
  StorageManagementBridge,
  StorageUsageSnapshot,
} from "@witcode/shared";
import { createPlatformFeedbackStore } from "./platformFeedback.js";
import { PlatformFeedbackOverlay } from "./PlatformFeedbackOverlay.js";
import {
  createTauriPlatform,
  getTauriPlatformControl,
  type TauriPlatformControl,
} from "./tauriPlatform.js";
import type { ResourceManagerTab } from "@witcode/ui";

/**
 * `IPlatformService` extension for the standalone resource manager window. The generic Tauri
 * platform Proxy exposes these bridge methods/events at runtime (they are listed in
 * `IMPLEMENTED_PLATFORM_METHODS` / `IMPLEMENTED_PLATFORM_EVENTS`); the vendored interface has no
 * declarations for them yet, so the shell narrows the platform locally instead of editing vendor.
 */
export interface ResourceManagerPlatform extends Partial<IPlatformService> {
  getResourceUsageSnapshot(): Promise<ResourceUsageSnapshot>;
  /** UI contract: fire-and-forget (`SYNC_VOID_PLATFORM_METHODS`). */
  setResourceUsageSamplingActive(active: boolean): void;
  openResourceManager?(): Promise<unknown>;
  getNetworkCaptureSnapshot(): Promise<NetworkCaptureSnapshot>;
  clearNetworkCapture(): Promise<void>;
  storageStartScan(): Promise<{ jobId: string }>;
  storageCancelScan(jobId: string): Promise<void>;
  storageGetSnapshot(): Promise<StorageUsageSnapshot | null>;
  storageClean(request: StorageCleanRequest): Promise<StorageCleanResult>;
  storageRevealPath(absolutePath: string): Promise<void>;
  /** Progress payload is the complete `StorageUsageSnapshot`; returns a sync disposer. */
  onStorageScanProgress?(
    listener: (snapshot: StorageUsageSnapshot) => void,
  ): () => void;
}

/** The four renderer bridges `ResourceManagerApp` consumes. */
export interface ResourceManagerBridges {
  getSnapshot: () => Promise<ResourceUsageSnapshot>;
  setSamplingActive: (active: boolean) => void;
  storage: StorageManagementBridge;
  network: NetworkCaptureBridge;
}

/**
 * Maps the Tauri platform Proxy onto the renderer-side bridge contracts expected by
 * `ResourceManagerApp` (`ui/src/resource-manager/contract.ts`). Kept pure so tests can assert
 * argument forwarding without mounting React.
 */
export function createResourceManagerBridges(
  platform: ResourceManagerPlatform,
): ResourceManagerBridges {
  const storage: StorageManagementBridge = {
    startScan: () => platform.storageStartScan(),
    // The UI passes the job id string; the platform Proxy wraps it back into `args[0]`.
    cancelScan: (jobId) => platform.storageCancelScan(jobId),
    getSnapshot: () => platform.storageGetSnapshot(),
    clean: (request) => platform.storageClean(request),
    revealPath: (absolutePath) => platform.storageRevealPath(absolutePath),
    subscribeScanProgress: (listener) => {
      const subscribe = platform.onStorageScanProgress;
      if (typeof subscribe !== "function") return () => {};
      return subscribe.call(platform, listener);
    },
  };
  const network: NetworkCaptureBridge = {
    getSnapshot: () => platform.getNetworkCaptureSnapshot(),
    clear: () => platform.clearNetworkCapture(),
  };
  return {
    getSnapshot: () => platform.getResourceUsageSnapshot(),
    setSamplingActive: (active) => platform.setResourceUsageSamplingActive(active),
    storage,
    network,
  };
}

function describeError(error: unknown): string {
  if (error instanceof Error) return error.message || error.name;
  if (typeof error === "string") return error;
  if (typeof error === "object" && error !== null) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string" && message.length > 0) return message;
    try {
      return JSON.stringify(error);
    } catch {
      return String(error);
    }
  }
  return String(error);
}

/** Minimal `renderFatalError` matching the main shell entrypoint's visible failure style. */
export function renderResourceManagerFatalError(
  container: HTMLElement,
  error: unknown,
): void {
  const message = describeError(error);
  container.textContent = `WitCode 启动失败：${message}`;
  container.setAttribute("role", "alert");
  container.style.padding = "24px";
  container.style.fontFamily = "system-ui, sans-serif";
  container.style.color = "#f87171";
  container.style.background = "#161616";
}

export interface ResourceManagerWindowOptions {
  /** Test seam: inject a fake platform instead of building the Tauri bridge. */
  platform?: ResourceManagerPlatform;
  /** Test seam: replace `react-dom/client`'s `createRoot`. */
  createRootFn?: (container: HTMLElement) => Root;
  initialTab?: ResourceManagerTab;
  refreshIntervalMs?: number;
}

/**
 * Standalone resource manager window entrypoint (`index.html?window=resource-manager`).
 *
 * Only creates the platform bridge and mounts `ResourceManagerApp`; it never opens the RPC
 * connection, plugin/session hub peers or the sandbox webview element used by the main window.
 */
export async function bootstrapResourceManagerWindow(
  options: ResourceManagerWindowOptions = {},
): Promise<void> {
  const container = document.getElementById("root");
  if (!container) {
    throw new Error("WitCode UI: #root element not found");
  }

  let platformControl: TauriPlatformControl | null = null;
  const feedback = createPlatformFeedbackStore({
    diagnosticsProvider: () => platformControl?.getDiagnostics() ?? null,
  });
  const platform: ResourceManagerPlatform =
    options.platform ??
    (createTauriPlatform({
      onPlatformError: feedback.report,
    }) as unknown as ResourceManagerPlatform);
  platformControl = getTauriPlatformControl(platform as unknown as IPlatformService);

  // Closing the window must stop Host-side sampling even if React never unmounts.
  let released = false;
  const releaseResources = (): void => {
    if (released) return;
    released = true;
    try {
      platform.setResourceUsageSamplingActive(false);
    } catch (error) {
      console.error("[witcode-shell] failed to stop resource usage sampling", error);
    }
    void platformControl?.dispose();
  };
  window.addEventListener("beforeunload", releaseResources, { once: true });
  window.addEventListener("pagehide", releaseResources, { once: true });

  const bridges = createResourceManagerBridges(platform);
  const isMacDesktop = navigator.userAgent.includes("Mac");
  const isWindowsDesktop = navigator.userAgent.includes("Windows");

  try {
    const root = (options.createRootFn ?? createRoot)(container);
    root.render(
      <AppErrorBoundary
        isDesktop
        isMacDesktop={isMacDesktop}
        isWindowsDesktop={isWindowsDesktop}
      >
        {/* The standalone window has no settingService/broadcastService; the provider follows
            the localStorage preference mirrored by the main window (and storage events). */}
        <WitCodeIntlProvider>
          <ResourceManagerApp
            getSnapshot={bridges.getSnapshot}
            setSamplingActive={bridges.setSamplingActive}
            storage={bridges.storage}
            network={bridges.network}
            initialTab={options.initialTab}
            refreshIntervalMs={options.refreshIntervalMs}
          />
          <PlatformFeedbackOverlay store={feedback} />
        </WitCodeIntlProvider>
      </AppErrorBoundary>,
    );
  } catch (error) {
    releaseResources();
    console.error("[witcode-shell] 资源管理器窗口启动失败：", error);
    renderResourceManagerFatalError(container, error);
  }
}