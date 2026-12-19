import { createRoot } from "react-dom/client";
import {
  AppErrorBoundary,
  Root,
  WitCodeIntlProvider,
  registerBaseWorkspaceServices,
  setReactErrorArmsReporter,
  setStreamClientId,
} from "@witcode/ui";
import "@witcode/ui/styles.css";
import { ChannelClient } from "@witcode/rpc";
import { RemoteServiceAccess } from "@witcode/client";
import { DesktopCommandIds } from "@witcode/shared";
import { TauriRpcProtocol } from "./tauriRpcProtocol.js";
import {
  createTauriPlatform,
  getTauriPlatformControl,
  type TauriPlatformControl,
} from "./tauriPlatform.js";
import { createPlatformFeedbackStore } from "./platformFeedback.js";
import { PlatformFeedbackOverlay } from "./PlatformFeedbackOverlay.js";
import { PluginSandboxHost } from "./pluginSandbox.js";
import { installSandboxWebviewElement } from "./sandboxWebview.js";
import {
  isResourceManagerWindowSearch,
  isUpdateStatusWindowSearch,
} from "./windowMode.js";

// 初始化主题：默认 Zai dark，后续由 useTheme hook 接管（与上游 desktop renderer 入口一致）。
{
  let saved = "zai-dark";
  try {
    saved = localStorage.getItem("witcode-theme") || "zai-dark";
  } catch {
    // localStorage 不可用时保持默认主题，不阻塞启动。
  }
  let prefersDark = false;
  try {
    prefersDark =
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches;
  } catch {
    prefersDark = false;
  }
  const resolved =
    saved === "system"
      ? prefersDark
        ? "dark"
        : "light"
      : saved === "dark" || saved === "zai-dark"
        ? "dark"
        : "light";
  const appliedTheme =
    saved === "system"
      ? resolved === "dark"
        ? "zai-dark"
        : "zai-light"
      : saved === "dark"
        ? "zai-dark"
        : saved === "light"
          ? "zai-light"
          : saved;
  if (resolved === "dark") document.documentElement.classList.add("dark");
  document.documentElement.classList.toggle("theme-zai-light", appliedTheme === "zai-light");
  document.documentElement.classList.toggle("theme-zai-dark", appliedTheme === "zai-dark");
}

const isMacDesktop = navigator.userAgent.includes("Mac");
const isWindowsDesktop = navigator.userAgent.includes("Windows");
const isLinuxDesktop = !isMacDesktop && !isWindowsDesktop;
document.documentElement.classList.toggle("platform-mac-desktop", isMacDesktop);
document.documentElement.classList.toggle("platform-windows-desktop", isWindowsDesktop);
document.documentElement.classList.toggle("platform-linux-desktop", isLinuxDesktop);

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

function renderFatalError(container: HTMLElement, error: unknown): void {
  const message = describeError(error);
  container.textContent = `WitCode 启动失败：${message}`;
  container.setAttribute("role", "alert");
  container.style.padding = "24px";
  container.style.fontFamily = "system-ui, sans-serif";
  container.style.color = "#f87171";
  container.style.background = "#161616";
}

async function bootstrap(): Promise<void> {
  const container = document.getElementById("root");
  if (!container) {
    throw new Error("WitCode UI: #root element not found");
  }

  let platformControl: TauriPlatformControl | null = null;
  const feedback = createPlatformFeedbackStore({
    diagnosticsProvider: () => platformControl?.getDiagnostics() ?? null,
  });
  // onPlatformError turns sync-void failures and hub peer startup degradation into a
  // dismissible banner plus a diagnostics panel (with copy) rendered alongside the app.
  const platform = createTauriPlatform({ onPlatformError: feedback.report });
  platformControl = getTauriPlatformControl(platform);
  // plugin-ui 的页面承载依赖 Electron 风格的 <webview>；在 React 挂载前安装沙箱实现。
  if (platform.pluginSandbox instanceof PluginSandboxHost) {
    installSandboxWebviewElement(platform.pluginSandbox);
  }
  let protocol: TauriRpcProtocol | null = null;
  let channelClient: ChannelClient | null = null;
  let released = false;
  const releaseResources = (): void => {
    if (released) return;
    released = true;
    channelClient?.dispose();
    protocol?.dispose();
    void platformControl?.dispose();
  };

  try {
    protocol = await TauriRpcProtocol.open();
    channelClient = new ChannelClient(protocol);
    const services = new RemoteServiceAccess(channelClient, {
      sourceServerManagementService: true,
      deviceSyncStateService: true,
      managedWorktreeService: true,
      managedWorktreeInventoryService: true,
      extensionsService: true,
    });
    // 先取 Rust 持久化的 deviceMid 再写 stream client id，保证与 Host/遥测一致；
    // 桥不可用时 primeDeviceId 会回退并返回 null，不影响启动。
    if (platformControl) await platformControl.primeDeviceId();
    registerBaseWorkspaceServices(services);
    if (platformControl) {
      // Host 侧 plugin-ui 沙箱登记与工作区面板清单都经 plugin-ui hub 回到本 WebView；
      // 连接失败只记录错误，UI 继续挂载并按 unavailable 语义提示。
      const agentService = (
        services as unknown as {
          witcodeAgentService?: {
            listPluginUiSurfaces?: (params: {
              workspacePath: string;
              workspaceIdentity?: string;
            }) => Promise<unknown>;
          };
        }
      ).witcodeAgentService;
      const listPluginUiSurfaces = agentService?.listPluginUiSurfaces;
      const listSurfaces =
        typeof listPluginUiSurfaces === "function"
          ? (params: { workspacePath: string; workspaceIdentity?: string }) =>
              listPluginUiSurfaces.call(agentService, params)
          : null;
      await platformControl.startPluginUiPeer(listSurfaces);
      await platformControl.startSessionPeer();
    }
    setStreamClientId(platform.getDeviceId());
    setReactErrorArmsReporter(platform);

    window.addEventListener("beforeunload", releaseResources, { once: true });
    window.addEventListener("pagehide", releaseResources, { once: true });

    createRoot(container).render(
      <AppErrorBoundary
        isDesktop
        isMacDesktop={isMacDesktop}
        isWindowsDesktop={isWindowsDesktop}
        onRestart={() => platform.executeDesktopCommand(DesktopCommandIds.RestartAfterCrash)}
      >
        <WitCodeIntlProvider
          settingService={services.settingService}
          broadcastService={services.broadcastService}
        >
          <Root
            services={services}
            platform={platform}
            isDesktop
            isMacDesktop={isMacDesktop}
            isWindowsDesktop={isWindowsDesktop}
            restoreSession
            supportsSettings
            assistantCodeCommentCardsEnabled
          />
          <PlatformFeedbackOverlay store={feedback} />
        </WitCodeIntlProvider>
      </AppErrorBoundary>,
    );
  } catch (error) {
    releaseResources();
    throw error;
  }
}

const rootContainer = document.getElementById("root");
if (isResourceManagerWindowSearch(window.location?.search)) {
  // 独立资源管理器窗口：只挂 Platform 桥 + ResourceManagerApp，不启动主窗口 RPC/peer。
  void import("./resourceManagerWindow.js")
    .then(({ bootstrapResourceManagerWindow }) => bootstrapResourceManagerWindow())
    .catch((error: unknown) => {
      console.error("[witcode-shell] 资源管理器窗口启动失败：", error);
      const container = document.getElementById("root") ?? rootContainer;
      if (container) renderFatalError(container, error);
    });
} else if (isUpdateStatusWindowSearch(window.location?.search)) {
  // 独立更新状态窗口：只做平台桥 + UpdateStatusWindowRoot 最小初始化，不启动主窗口 RPC/peer。
  void import("./updateStatusWindow.js")
    .then(({ bootstrapUpdateStatusWindow }) => bootstrapUpdateStatusWindow())
    .catch((error: unknown) => {
      console.error("[witcode-shell] 更新状态窗口启动失败：", error);
      const container = document.getElementById("root") ?? rootContainer;
      if (container) renderFatalError(container, error);
    });
} else {
  void bootstrap().catch((error: unknown) => {
    console.error("[witcode-shell] 桌面 UI 启动失败：", error);
    if (rootContainer) renderFatalError(rootContainer, error);
  });
}
