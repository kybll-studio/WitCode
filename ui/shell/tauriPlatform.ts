import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import {
  unwrapRemoteWorkspaceBindResult,
  type BindRemoteWorkspaceSessionContextIpcResult,
  type BindRemoteWorkspaceSessionContextResult,
  type IPlatformService,
  type MicrophoneAccessResetResult,
  type MicrophoneAccessResult,
  type MicrophoneSettingsTarget,
  type PrintPageToPdfResult,
} from "@witcode/shared";
import { parsePlatformEventPayload, type PlatformEventPayload } from "./tauriRpcCodec.js";
import { sanitizeDiagnosticMessage } from "./diagnosticSanitize.js";
import type { HubPeerStatus } from "./hubPeer.js";
import { PluginSandboxHost, type PluginUiSurfaceLister } from "./pluginSandbox.js";
import {
  attachBrowserPlaceholderBridge,
  notifyBrowserPlaceholderNavigated,
} from "./sandboxWebview.js";
import { SessionMentionPeer } from "./sessionPeer.js";

/** Rust -> renderer platform event push (payload: { subscriptionId, payload }). */
export const TAURI_PLATFORM_EVENT = "witcode://platform-event";

export const PLATFORM_METHOD_NOT_IMPLEMENTED_PREFIX = "Platform method not implemented: ";

/** Tauri command that delivers renderer responses for Web remote control round-trip events. */
export const WITCODE_PLATFORM_RESPOND_COMMAND = "witcode_platform_respond";

/**
 * Web remote control renderer request events whose handler return value / Promise result must
 * be sent back to Rust. All other platform events stay strictly one-way.
 */
const WEB_REMOTE_RENDERER_RESPONSE_EVENTS = new Set([
  "onWebRemoteControlReconnectWorkspace",
  "onWebRemoteControlRendererAction",
]);

const DEVICE_ID_STORAGE_KEY = "witcode.deviceId";
const MAX_EARLY_EVENTS_PER_SUBSCRIPTION = 64;
const MAX_EARLY_SUBSCRIPTIONS = 128;
const MAX_DIAGNOSTIC_FAILURES = 32;

/**
 * Platform action names the Tauri bridge exposes as callable functions.
 *
 * Synchronized with `src-tauri/src/platform/action.rs` `parse_action` arms plus the
 * `src-tauri/src/platform/browser/action.rs` `BROWSER_METHODS`. One parseable Rust action is
 * intentionally excluded:
 * - `createLocalMediaPreviewUrl`: implemented in Rust (`files.rs`), but the Tauri platform
 *   explicitly overrides it to `undefined` (see `overrides`).
 *
 * The list also contains wire actions backing synchronous properties/overrides
 * (`microphoneEnsureAccess` / `microphoneResetAccess` / `microphoneOpenSettings` are called by
 * the `microphone` override; `isLocalDevelopmentRuntime` is overridden as a UI-only hint) and
 * bridge actions that exist in Rust but honestly fail in this build (see `CONTRACT.md` §2,
 * "implemented but honestly unavailable"). `getPreinstalledToolsState` is the real capability
 * probe for preinstalled tools: the snapshot reports the live installer runtime state
 * (`runtimeAvailable: true` once the runtime initializes; `false` with a stable
 * `unavailableReason` while uninitialized or after an initialization failure), and the dialog
 * gates its controls on that rather than invoking `executePreinstalledToolsCommand` (which
 * fails explicitly for direct callers while unavailable or initializing).
 * Being listed means the Proxy forwards
 * `witcode_platform_call` for the method; it does not guarantee success. Anything not listed is
 * exposed as `undefined` by the platform Proxy so capability probes
 * (`if (!platform.x)` / `typeof platform.x === "function"`) reflect which bridge methods exist
 * instead of fabricating a function for unimplemented bridge actions.
 */
export const IMPLEMENTED_PLATFORM_METHODS: readonly string[] = [
  "selectDirectory",
  "selectDirectories",
  "selectFile",
  "selectFiles",
  "openExternal",
  "openInFileManager",
  "openExternalFile",
  "openFeedback",
  "openCommunity",
  "canOpenCommunity",
  "getSystemLanguageTag",
  "getSystemLocale",
  "getComputerUsername",
  "getDeviceId",
  "getPathForFile",
  "setTitleBarTheme",
  "setApplicationLocale",
  "getDesktopWindowChromeState",
  "getDesktopZoomLevel",
  "getWindowControlsOverlayMetrics",
  "executeDesktopCommand",
  "showTaskNotification",
  "syncWindowUnreadCount",
  "getCloseToTrayCapability",
  "getUpdateState",
  "getAutoUpdatePreferences",
  "setAutoDownloadAndInstallUpdates",
  "skipUpdateVersion",
  "acknowledgePostUpdateReleaseNotes",
  "downloadUpdate",
  "cancelUpdateDownload",
  "quitAndInstallUpdate",
  "registerOAuthState",
  "notifyRendererReady",
  "createTempTextAttachment",
  "materializeWorkflowArtifactFile",
  "saveFile",
  "exportLogs",
  "getChromeExtensionBridgeStatus",
  "listSSHConfigAliases",
  "isDockerAvailable",
  "listDockerContainers",
  "listWSLDistros",
  "getWitCodeStdioTapDevState",
  "getInstalledEditors",
  "openInEditor",
  "loadMcpFromUserDirectory",
  "saveMcpToUserDirectory",
  "migrateLegacyCommonMcp",
  "setReplyLanguage",
  "syncAppSettings",
  "syncTelemetryContext",
  "syncWindowTabs",
  "syncActiveTaskSession",
  "activateOrSetWorkspace",
  "setShortcutRecordingActive",
  "getDesktopSessionActivity",
  "reportTelemetryEvent",
  "reportArmsCustomEvent",
  "getRendererActionTraceConfig",
  "reportRendererActionTraceBatch",
  "reportLocalTtftBatch",
  "reportRendererHeapSample",
  "showExtensionNotification",
  "updateDataBaseDir",
  "getWebRemoteControlStatus",
  "connectRemote",
  "cancelPendingRemoteConnection",
  "bindRemoteWorkspaceSessionContext",
  "disposeRemoteSession",
  "requestSourceSettingsAttachment",
  "startWebRemoteControl",
  "stopWebRemoteControl",
  "notifyWebRemoteControlAuthStateChanged",
  "syncWebRemoteControlWorkspaces",
  "printPageToPdf",
  "openUpdateStatusWindow",
  // Resource manager window actions (see `src-tauri/src/platform/action.rs`). The standalone
  // `resource-manager` renderer uses these through `ui/shell/resourceManagerWindow.tsx`.
  "openResourceManager",
  "getResourceUsageSnapshot",
  "setResourceUsageSamplingActive",
  "getNetworkCaptureSnapshot",
  "clearNetworkCapture",
  "storageStartScan",
  "storageCancelScan",
  "storageGetSnapshot",
  "storageClean",
  "storageRevealPath",
  "microphoneEnsureAccess",
  "microphoneResetAccess",
  "microphoneOpenSettings",
  "getPreinstalledToolsState",
  "executePreinstalledToolsCommand",
  "openCuaPermissionOnboarding",
  "cancelCuaPermissionOnboarding",
  "prepareCuaHelperPermissionDrag",
  "startCuaHelperPermissionDrag",
  "isLocalDevelopmentRuntime",
  "getFileApplications",
  "openFileWithApplication",
  "getApplicationIcon",
  "captureWindowScreenshot",
  "browserViewRestoreTabs",
  "browserViewReportResidency",
  "browserViewUpdateViewport",
  "browserViewAttachGuest",
  "browserViewDetachGuest",
  "browserViewLoadUrl",
  "browserViewGoBack",
  "browserViewGoForward",
  "browserViewReload",
  "browserViewStop",
  "browserViewGetViewState",
  "browserViewCloseTab",
  "captureBrowserGuestPage",
  "browserViewPromoteDraftTabs",
  "browserViewSuspendReady",
  "browserViewEnsureResident",
  "resolveEmbeddedBrowserPermissionPrompt",
  "getEmbeddedBrowserSitePermissions",
  "setEmbeddedBrowserSitePermission",
  "resetEmbeddedBrowserSitePermission",
  "clearEmbeddedBrowserSitePermissions",
  "resolveBrowserPreviewSource",
  "signBrowserPreviewUrl",
  "browserViewScreenshotSurfaceReady",
  "importChromeBrowserData",
  "clearEmbeddedBrowserData",
  "openChromeExtensionDirectory",
  "openBrowserExtensionsPage",
];

/**
 * Platform events registered in Rust `src-tauri/src/platform/mod.rs`
 * `SUPPORTED_PLATFORM_EVENTS`. Every other `on*` subscription is `undefined` on the Proxy.
 */
export const IMPLEMENTED_PLATFORM_EVENTS: readonly string[] = [
  "onWindowFullscreenChanged",
  "onDesktopWindowChromeStateChanged",
  "onWindowControlsOverlayChanged",
  "onDesktopZoomLevelChanged",
  "onTaskNotificationClick",
  "onOpenFeedbackDialog",
  "onApplicationLocaleChanged",
  "onUpdateStateChanged",
  "onUpdateReady",
  "onUpdateCheckResult",
  "onPostUpdateReleaseNotes",
  "onOAuthCallback",
  "onPaymentCallback",
  "onShareImport",
  "onNewTask",
  "onOpenWorkspace",
  "onOpenWorkspacePath",
  "onOpenAttachmentPaths",
  "onFocusTab",
  "onNewTab",
  "onCloseActiveContextRequest",
  "onOpenTicketsPanel",
  "onSettingsChanged",
  "onOpenBrowserUrl",
  "onExtensionNotificationClick",
  "onChromeExtensionBridgeStatusChanged",
  "onRendererActionTraceConfigChanged",
  "onWebRemoteControlStatusChanged",
  "onBrowserViewCloseTab",
  "onBrowserViewViewportChanged",
  "onBrowserViewSuspend",
  "onBrowserViewRestore",
  "onBrowserViewReady",
  "onBrowserViewState",
  "onBrowserViewOperation",
  "onBrowserViewVisibility",
  "onBrowserViewDownloadStarted",
  "onEmbeddedBrowserPermissionPrompt",
  "onRemoteConnectionLog",
  "onRemoteSessionClosed",
  "onRemoteSessionReconnected",
  "onPreinstalledToolsState",
  "onWebRemoteControlReconnectWorkspace",
  "onWebRemoteControlRendererAction",
  "onBrowserViewScreenshotSurfacePrepare",
  "onBrowserViewScreenshotSurfaceRelease",
  // Storage scan progress carries the full `StorageUsageSnapshot` payload.
  "onStorageScanProgress",
];

const implementedPlatformMethodSet = new Set(IMPLEMENTED_PLATFORM_METHODS);
const implementedPlatformEventSet = new Set(IMPLEMENTED_PLATFORM_EVENTS);

/** True when the Tauri platform bridge exposes `method` as a callable function. */
export function isPlatformMethodImplemented(method: string): boolean {
  return implementedPlatformMethodSet.has(method);
}

/** True when the Tauri platform bridge accepts `witcode_platform_subscribe` for `event`. */
export function isPlatformEventImplemented(event: string): boolean {
  return implementedPlatformEventSet.has(event);
}

/** IPlatformService methods whose contract is synchronous `void` (fire-and-forget). */
const SYNC_VOID_PLATFORM_METHODS = new Set<string>([
  "openExternal",
  "notifyWebRemoteControlAuthStateChanged",
  "cancelCuaPermissionOnboarding",
  "startCuaHelperPermissionDrag",
  "registerOAuthState",
  "notifyRendererReady",
  "showTaskNotification",
  "reportRendererActionTraceBatch",
  "reportLocalTtftBatch",
  "reportRendererHeapSample",
  "syncWindowTabs",
  "syncTelemetryContext",
  "syncWebRemoteControlWorkspaces",
  "syncWindowUnreadCount",
  "syncActiveTaskSession",
  "syncAppSettings",
  "setShortcutRecordingActive",
  // Resource manager sampling toggle is fire-and-forget in the UI contract.
  "setResourceUsageSamplingActive",
  "resolveEmbeddedBrowserPermissionPrompt",
  "browserViewScreenshotSurfaceReady",
]);

const NON_MEMBER_PROPERTIES = new Set<string>([
  "then",
  "catch",
  "finally",
  "toJSON",
  "constructor",
  "toString",
  "valueOf",
  "hasOwnProperty",
  "isPrototypeOf",
  "propertyIsEnumerable",
  "toLocaleString",
  "__proto__",
  "$$typeof",
  "__esModule",
]);

const PLATFORM_CONTROL_SYMBOL = Symbol("witcode.tauriPlatformControl");

export type TauriPlatformInvoke = (
  command: string,
  args?: Record<string, unknown>,
) => Promise<unknown>;

export type TauriPlatformListen = <T>(
  event: string,
  handler: (event: { payload: T }) => void,
) => Promise<UnlistenFn>;

export interface TauriPlatformOptions {
  /** Test seams; production callers should omit these. */
  invoke?: TauriPlatformInvoke;
  listen?: TauriPlatformListen;
  /**
   * Overrides used by pure tests; production uses Vite `import.meta.env.DEV`. UI-side hint only
   * (see `ui/shell/CONTRACT.md` §2); security must never depend on this flag.
   */
  isLocalDevelopmentRuntime?: boolean;
  deviceId?: string;
  /**
   * Observable failure hook for fire-and-forget operations that cannot throw to callers:
   * sync-void platform methods, event subscriptions, hub peer startup and dispose steps.
   * Failures are also logged with `console.error` (method/event name included) and retained in
   * `TauriPlatformControl.getDiagnostics()`.
   */
  onPlatformError?: (failure: PlatformFailure) => void;
}

export type PlatformFailureSource =
  | "sync-void"
  | "subscription"
  | "peer-start"
  | "dispose";

export interface PlatformFailure {
  source: PlatformFailureSource;
  /** Method name, event name, hub peer role, or lifecycle step that failed. */
  name: string;
  message: string;
  timestamp: number;
}

export interface TauriPlatformPeerDiagnostics {
  status: HubPeerStatus | null;
  lastFailure: PlatformFailure | null;
}

export interface TauriPlatformDiagnostics {
  /** Recent failures, oldest first (bounded). */
  failures: PlatformFailure[];
  peers: {
    "plugin-ui": TauriPlatformPeerDiagnostics;
    "session-agent": TauriPlatformPeerDiagnostics;
  };
}

/**
 * Internal lifecycle hooks attached to the platform proxy (not part of `IPlatformService`).
 * The shell entry uses them to align the device id with Rust before mounting React and to
 * release platform subscriptions during page teardown.
 */
export interface TauriPlatformControl {
  /**
   * Resolves the stable Rust-side `getDeviceId` value so the synchronous `getDeviceId()` API
   * returns the same id the Host persists in `telemetry-state.json`. Falls back to the local
   * id (returns `null`) when the bridge is unavailable.
   */
  primeDeviceId(): Promise<string | null>;
  /**
   * Connects this WebView as the `plugin-ui` hub peer. The shell entrypoint calls it once the
   * agent service is available; `listSurfaces` answers the hub's workspace surface query.
   * Returns `null` (after logging) when the hub bridge cannot be established so the UI still
   * mounts and reports the canonical `unavailable` errors.
   */
  startPluginUiPeer(listSurfaces?: PluginUiSurfaceLister | null): Promise<HubPeerStatus | null>;
  /** Connects this WebView as the `session-agent` hub peer (mention calls fail explicitly). */
  startSessionPeer(): Promise<HubPeerStatus | null>;
  /**
   * Removes the global event listener, disconnects the hub peers, releases registered sandbox
   * documents, and unsubscribes every active platform subscription.
   */
  dispose(): Promise<void>;
  /**
   * Snapshot of observable failures (sync-void methods, subscriptions, peer startup/dispose)
   * and hub peer connection state. UI can read this to surface startup degradation.
   */
  getDiagnostics(): TauriPlatformDiagnostics;
}

/** Returns the internal control hooks for a platform created by `createTauriPlatform`. */
export function getTauriPlatformControl(
  platform: IPlatformService,
): TauriPlatformControl | null {
  if (typeof platform !== "object" || platform === null) return null;
  const value = (platform as unknown as Record<PropertyKey, unknown>)[PLATFORM_CONTROL_SYMBOL];
  if (typeof value !== "object" || value === null) return null;
  const control = value as Partial<TauriPlatformControl>;
  if (
    typeof control.primeDeviceId !== "function" ||
    typeof control.dispose !== "function"
  ) {
    return null;
  }
  return control as TauriPlatformControl;
}

type PlatformEventHandler = (payload: unknown) => unknown;

interface PlatformSubscription {
  event: string;
  handler: PlatformEventHandler;
}

interface SubscribeState {
  disposed: boolean;
  subscriptionId: string | null;
}

interface EventBridgeAttempt {
  ready: boolean;
  error: unknown;
}

interface SubscriptionBridge {
  invokeFn: TauriPlatformInvoke;
  ensureEventBridge: () => Promise<EventBridgeAttempt>;
  subscriptions: Map<string, PlatformSubscription>;
  earlyEvents: Map<string, unknown[]>;
  invokeHandler: (eventName: string, handler: PlatformEventHandler, payload: unknown) => void;
  trackUnsubscribe: (pending: Promise<void>) => void;
  isDisposed: () => boolean;
  reportFailure: (error: unknown) => void;
}

const defaultInvoke: TauriPlatformInvoke = (command, args) => invoke<unknown>(command, args);

const defaultListen: TauriPlatformListen = (event, handler) =>
  listen(event, handler as Parameters<typeof listen>[1]);

function errorMessageOf(error: unknown): string {
  if (error === null || error === undefined) return "";
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  if (typeof error === "object") {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string") return message;
    try {
      return JSON.stringify(error);
    } catch {
      return String(error);
    }
  }
  return String(error);
}

function normalizePlatformError(method: string, error: unknown): Error {
  const message = errorMessageOf(error).trim();
  if (
    message.startsWith(PLATFORM_METHOD_NOT_IMPLEMENTED_PREFIX) ||
    message === PLATFORM_METHOD_NOT_IMPLEMENTED_PREFIX.trim()
  ) {
    return new Error(message);
  }
  // A missing bridge command or a missing Tauri runtime means no platform capability
  // exists yet: report the canonical, explicit failure instead of a Tauri internal.
  const bridgeUnavailable =
    message.length === 0 ||
    (/witcode_platform_(?:call|subscribe|unsubscribe)/i.test(message) &&
      /not found|unknown|not registered/i.test(message)) ||
    /__TAURI_INTERNALS__|window is not defined|not running inside tauri|reading ['"](?:invoke|listen|transformCallback)['"]/i.test(
      message,
    );
  if (bridgeUnavailable) {
    return new Error(`${PLATFORM_METHOD_NOT_IMPLEMENTED_PREFIX}${method}`);
  }
  return new Error(message);
}

function readSubscriptionId(value: unknown): string | null {
  if (typeof value !== "object" || value === null) return null;
  const subscriptionId = (value as { subscriptionId?: unknown }).subscriptionId;
  return typeof subscriptionId === "string" && subscriptionId.length > 0 ? subscriptionId : null;
}

function decodeBase64ToArrayBuffer(encoded: string): ArrayBuffer {
  const binary = globalThis.atob(encoded);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.charCodeAt(index);
  }
  return bytes.buffer;
}

/**
 * The Rust B1 bridge returns `{ success: true, dataBase64, mimeType, size }` because a Tauri
 * JSON IPC cannot carry raw binary; the renderer contract expects `{ success: true, data: ArrayBuffer }`.
 */
export function normalizeCaptureBrowserGuestPageResult(raw: unknown): unknown {
  if (typeof raw !== "object" || raw === null) {
    return { success: false, error: "capture_failed" };
  }
  const result = raw as {
    success?: unknown;
    data?: unknown;
    dataBase64?: unknown;
    error?: unknown;
  };
  if (result.success === true) {
    if (result.data instanceof ArrayBuffer) {
      return { success: true, data: result.data };
    }
    if (typeof result.dataBase64 === "string") {
      try {
        return { success: true, data: decodeBase64ToArrayBuffer(result.dataBase64) };
      } catch {
        return { success: false, error: "capture_failed" };
      }
    }
    return { success: false, error: "capture_failed" };
  }
  return {
    success: false,
    error: typeof result.error === "string" ? result.error : "capture_failed",
  };
}

/**
 * The Rust `printPageToPdf` bridge returns `{ success: true, dataBase64, mimeType, size }` (Tauri
 * JSON IPC cannot carry raw binary); the renderer contract expects `{ success: true, data: ArrayBuffer }`.
 * Explicit failure codes (`print_in_progress`, `print_failed`, `print_unsupported`) are preserved.
 * A base64 payload must decode to a non-empty PDF (`%PDF-` magic), matching the Rust bridge's
 * own validation; malformed/empty successes are reported as `print_failed`.
 */
export function normalizePrintPageToPdfResult(raw: unknown): PrintPageToPdfResult {
  if (typeof raw !== "object" || raw === null) {
    return { success: false, error: "print_failed" };
  }
  const result = raw as {
    success?: unknown;
    data?: unknown;
    dataBase64?: unknown;
    error?: unknown;
  };
  if (result.success === true) {
    if (result.data instanceof ArrayBuffer) {
      // Same defensive sanity check as the base64 path: never report an empty or
      // non-PDF buffer as a successful export.
      if (!hasPdfMagic(result.data)) {
        return { success: false, error: "print_failed" };
      }
      return { success: true, data: result.data };
    }
    if (typeof result.dataBase64 === "string") {
      try {
        const decoded = decodeBase64ToArrayBuffer(result.dataBase64);
        if (!hasPdfMagic(decoded)) {
          return { success: false, error: "print_failed" };
        }
        return { success: true, data: decoded };
      } catch {
        return { success: false, error: "print_failed" };
      }
    }
    return { success: false, error: "print_failed" };
  }
  const error =
    typeof result.error === "string" && result.error.length > 0
      ? result.error
      : "print_failed";
  return { success: false, error };
}

function hasPdfMagic(buffer: ArrayBuffer): boolean {
  if (buffer.byteLength < 5) return false;
  const bytes = new Uint8Array(buffer, 0, 5);
  return (
    bytes[0] === 0x25 && // %
    bytes[1] === 0x50 && // P
    bytes[2] === 0x44 && // D
    bytes[3] === 0x46 && // F
    bytes[4] === 0x2d // -
  );
}

function isNonEmptyBindString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function isValidBindRemoteWorkspaceSessionContextResult(
  value: unknown,
): value is BindRemoteWorkspaceSessionContextResult {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return false;
  }
  const result = value as Record<string, unknown>;
  // Required contract fields (`BindRemoteWorkspaceSessionContextResult`).
  if (
    !isNonEmptyBindString(result.remoteSessionId) ||
    !isNonEmptyBindString(result.workspacePath) ||
    !isNonEmptyBindString(result.workspaceIdentity)
  ) {
    return false;
  }
  if (result.sourceServerId !== undefined && typeof result.sourceServerId !== "string") {
    return false;
  }
  if (
    result.workspacePurpose !== undefined &&
    result.workspacePurpose !== "project" &&
    result.workspacePurpose !== "conversation"
  ) {
    return false;
  }
  if (
    result.previousWorkspaceIdentity !== undefined &&
    typeof result.previousWorkspaceIdentity !== "string"
  ) {
    return false;
  }
  return true;
}

/**
 * The Rust `bindRemoteWorkspaceSessionContext` bridge returns the contract's structured IPC
 * result (`{ success: true, result }` / `{ success: false, error, reasonCode?, retryable? }`).
 * Unwrap it into the success result or an `Error` carrying `code` / `retryable`.
 *
 * The success `result` shape is validated against `BindRemoteWorkspaceSessionContextResult`
 * (non-empty `remoteSessionId`/`workspacePath`/`workspaceIdentity`, optional field types);
 * malformed payloads throw `invalid remote workspace bind result` instead of returning `undefined`.
 */
export function normalizeBindRemoteWorkspaceSessionContextResult(
  raw: unknown,
): BindRemoteWorkspaceSessionContextResult {
  if (typeof raw !== "object" || raw === null) {
    throw new Error("invalid remote workspace bind result");
  }
  const candidate = raw as { success?: unknown; error?: unknown; result?: unknown };
  if (typeof candidate.success !== "boolean") {
    throw new Error("invalid remote workspace bind result");
  }
  if (candidate.success === false && typeof candidate.error !== "string") {
    throw new Error("invalid remote workspace bind result");
  }
  if (
    candidate.success === true &&
    !isValidBindRemoteWorkspaceSessionContextResult(candidate.result)
  ) {
    throw new Error("invalid remote workspace bind result");
  }
  return unwrapRemoteWorkspaceBindResult(raw as BindRemoteWorkspaceSessionContextIpcResult);
}

/**
 * Rust `browserViewLoadUrl` 的契约返回值为 void（上游 Electron 亦是如此），但 FR-2 的本地 HTML
 * 预览会由 main 校验后把源 `file://` 换成签名 `witcode-html://` 再加载。若 Rust 侧以附加返回
 * 值给出实际加载 URL（字符串或 `{ url }`），占位 `<webview>` 需要用它更新 getURL()，这样
 * 外部打开/设计写回才能走 `resolveBrowserPreviewSource` 验签；否则保持请求 URL，不伪造结果。
 */
export function readBrowserViewNavigatedUrl(result: unknown, requestedUrl: string): string {
  const candidate =
    typeof result === "string"
      ? result
      : result &&
          typeof result === "object" &&
          "url" in result &&
          typeof (result as { url?: unknown }).url === "string"
        ? (result as { url: string }).url
        : null;
  if (!candidate) return requestedUrl;
  const trimmed = candidate.trim();
  return /^[a-zA-Z][a-zA-Z\d+.-]*:/.test(trimmed) ? trimmed : requestedUrl;
}

function createDeviceId(): string {
  const cryptoApi = globalThis.crypto as Crypto | undefined;
  if (cryptoApi && typeof cryptoApi.randomUUID === "function") {
    try {
      return cryptoApi.randomUUID();
    } catch {
      // fall through
    }
  }
  return `witcode-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 12)}`;
}

function readOrCreateDeviceId(explicitDeviceId: string | undefined, cache: { value: string | null }): string {
  if (cache.value) return cache.value;
  const provided = explicitDeviceId?.trim();
  if (provided) {
    cache.value = provided;
    return provided;
  }
  try {
    const storage = globalThis.localStorage;
    const existing = storage?.getItem(DEVICE_ID_STORAGE_KEY)?.trim();
    if (existing) {
      cache.value = existing;
      return existing;
    }
    const generated = createDeviceId();
    storage?.setItem(DEVICE_ID_STORAGE_KEY, generated);
    cache.value = generated;
    return generated;
  } catch {
    // localStorage may be unavailable; keep an in-memory stable id for this webview.
    cache.value = createDeviceId();
    return cache.value;
  }
}

function createPlatformSubscription(
  eventName: string,
  handler: PlatformEventHandler,
  subscriptionArgs: unknown[],
  bridge: SubscriptionBridge,
): () => void {
  const state: SubscribeState = { disposed: false, subscriptionId: null };

  if (bridge.isDisposed()) {
    const message = `platform subscription unavailable after dispose: ${eventName}`;
    console.error(`[witcode-shell] ${message}`);
    bridge.reportFailure(new Error(message));
    return () => {};
  }

  const unsubscribe = (subscriptionId: string): void => {
    bridge.subscriptions.delete(subscriptionId);
    bridge.earlyEvents.delete(subscriptionId);
    const pending = Promise.resolve()
      .then(() => bridge.invokeFn("witcode_platform_unsubscribe", { subscriptionId }))
      .then(() => undefined)
      .catch((error: unknown) => {
        const normalized = normalizePlatformError(eventName, error);
        console.error(
          `[witcode-shell] witcode_platform_unsubscribe failed for ${eventName}`,
          normalized,
        );
        bridge.reportFailure(normalized);
      });
    bridge.trackUnsubscribe(pending);
  };

  void (async () => {
    const attempt = await bridge.ensureEventBridge();
    if (state.disposed || bridge.isDisposed()) return;
    if (!attempt.ready) {
      // Use the error captured by this attempt instead of shared mutable state: a concurrent
      // retry that succeeds must not erase the detail for this failed subscription.
      const detail = sanitizeDiagnosticMessage(errorMessageOf(attempt.error)).trim();
      const message = detail
        ? `platform subscription unavailable: ${eventName}: ${detail}`
        : `platform subscription unavailable: ${eventName}`;
      console.error(`[witcode-shell] ${message}`);
      bridge.reportFailure(new Error(message));
      return;
    }
    let result: unknown;
    try {
      result = await bridge.invokeFn("witcode_platform_subscribe", {
        event: eventName,
        args: subscriptionArgs,
      });
    } catch (error) {
      const normalized = normalizePlatformError(eventName, error);
      console.error(
        `[witcode-shell] witcode_platform_subscribe failed for ${eventName}`,
        normalized,
      );
      bridge.reportFailure(normalized);
      return;
    }
    const subscriptionId = readSubscriptionId(result);
    if (!subscriptionId) {
      const invalid = new Error(
        `witcode_platform_subscribe returned invalid subscriptionId for ${eventName}`,
      );
      console.error(
        `[witcode-shell] witcode_platform_subscribe returned invalid subscriptionId for ${eventName}`,
      );
      bridge.reportFailure(invalid);
      return;
    }
    if (state.disposed || bridge.isDisposed()) {
      unsubscribe(subscriptionId);
      return;
    }
    state.subscriptionId = subscriptionId;
    bridge.subscriptions.set(subscriptionId, { event: eventName, handler });
    const early = bridge.earlyEvents.get(subscriptionId);
    if (early) {
      bridge.earlyEvents.delete(subscriptionId);
      for (const payload of early) {
        if (state.disposed || bridge.isDisposed()) break;
        bridge.invokeHandler(eventName, handler, payload);
      }
    }
  })();

  return () => {
    if (state.disposed) return;
    state.disposed = true;
    if (state.subscriptionId) {
      const subscriptionId = state.subscriptionId;
      state.subscriptionId = null;
      unsubscribe(subscriptionId);
    }
  };
}

/**
 * Phase 0 `IPlatformService` over the generic Rust platform bridge.
 *
 * - Async methods dispatch through `witcode_platform_call`; unimplemented methods reject
 *   with `Platform method not implemented: <name>`.
 * - `on*` methods subscribe through `witcode_platform_subscribe` / `unsubscribe` and
 *   return a synchronous disposer.
 * - Synchronous properties/constants report honest Tauri values. `pluginSandbox` is a real
 *   `PluginSandboxHost` (hub peer + Rust sandbox documents), but it performs no I/O until the
 *   shell entrypoint calls `startPluginUiPeer()`. `microphone` forwards to the Rust bridge
 *   (Windows registry consent probe; honest `unsupported`/`failed` elsewhere);
 *   `createLocalMediaPreviewUrl` stays unavailable instead of faking success.
 *   `getPathForFile()` and `getWindowControlsOverlayMetrics()` return `null`, matching the
 *   Rust bridge's `Null` responses; native file dialogs and local file openers are
 *   implemented in Rust, so `canOpenLocalFiles` / `canSelectFilePath` report `true`.
 */
export function createTauriPlatform(options: TauriPlatformOptions = {}): IPlatformService {
  const invokeFn = options.invoke ?? defaultInvoke;
  const listenFn = options.listen ?? defaultListen;
  const subscriptions = new Map<string, PlatformSubscription>();
  const earlyEvents = new Map<string, unknown[]>();
  const methodCache = new Map<string, (...args: unknown[]) => unknown>();
  const subscriptionMethodCache = new Map<string, (...args: unknown[]) => () => void>();
  const deviceIdCache: { value: string | null } = { value: null };
  const activeSubscriptionDisposers = new Set<() => void>();
  const pendingUnsubscribes = new Set<Promise<void>>();
  let eventBridgeReady: Promise<EventBridgeAttempt> | null = null;
  let eventBridgeUnlisten: UnlistenFn | null = null;
  let disposed = false;
  let disposePromise: Promise<void> | null = null;

  const failures: PlatformFailure[] = [];
  const peerDiagnostics: TauriPlatformDiagnostics["peers"] = {
    "plugin-ui": { status: null, lastFailure: null },
    "session-agent": { status: null, lastFailure: null },
  };

  const snapshotDiagnostics = (): TauriPlatformDiagnostics => ({
    failures: failures.map((failure) => ({ ...failure })),
    peers: {
      "plugin-ui": {
        status: peerDiagnostics["plugin-ui"].status
          ? { ...peerDiagnostics["plugin-ui"].status! }
          : null,
        lastFailure: peerDiagnostics["plugin-ui"].lastFailure
          ? { ...peerDiagnostics["plugin-ui"].lastFailure! }
          : null,
      },
      "session-agent": {
        status: peerDiagnostics["session-agent"].status
          ? { ...peerDiagnostics["session-agent"].status! }
          : null,
        lastFailure: peerDiagnostics["session-agent"].lastFailure
          ? { ...peerDiagnostics["session-agent"].lastFailure! }
          : null,
      },
    },
  });

  const recordFailure = (
    source: PlatformFailureSource,
    name: string,
    error: unknown,
  ): PlatformFailure => {
    const rawMessage = sanitizeDiagnosticMessage(errorMessageOf(error));
    const message =
      rawMessage.length > 0
        ? rawMessage
        : error instanceof Error && error.name.trim().length > 0
          ? sanitizeDiagnosticMessage(error.name)
          : "unknown error";
    const failure: PlatformFailure = { source, name, message, timestamp: Date.now() };
    failures.push(failure);
    if (failures.length > MAX_DIAGNOSTIC_FAILURES) {
      failures.splice(0, failures.length - MAX_DIAGNOSTIC_FAILURES);
    }
    if (source === "peer-start" && (name === "plugin-ui" || name === "session-agent")) {
      peerDiagnostics[name].lastFailure = failure;
    }
    if (options.onPlatformError) {
      try {
        options.onPlatformError({ ...failure });
      } catch (callbackError) {
        console.error("[witcode-shell] onPlatformError callback failed", callbackError);
      }
    }
    return failure;
  };

  const invokeHandler = (eventName: string, handler: PlatformEventHandler, payload: unknown): void => {
    if (disposed) return;
    const responseBridge = WEB_REMOTE_RENDERER_RESPONSE_EVENTS.has(eventName);
    const readResponseRequestId = (): string | null => {
      if (typeof payload !== "object" || payload === null) return null;
      const requestId = (payload as { requestId?: unknown }).requestId;
      return typeof requestId === "string" && requestId.trim().length > 0 ? requestId : null;
    };
    const reportResponseFailure = (error: unknown): void => {
      console.error(`[witcode-shell] witcode_platform_respond failed for ${eventName}`, error);
      recordFailure("subscription", eventName, error);
    };
    const sendRendererResponse = (args: Record<string, unknown>): void => {
      let pending: Promise<unknown>;
      try {
        pending = invokeFn(WITCODE_PLATFORM_RESPOND_COMMAND, args);
      } catch (error: unknown) {
        reportResponseFailure(error);
        return;
      }
      void pending.catch((error: unknown) => {
        reportResponseFailure(error);
      });
    };
    const deliverResponse = (result: unknown): void => {
      const requestId = readResponseRequestId();
      if (!requestId) {
        console.error(
          `[witcode-shell] ${eventName} payload has no valid requestId; renderer response was not delivered`,
        );
        return;
      }
      const response = result === undefined ? null : result;
      sendRendererResponse({ event: eventName, requestId, response });
    };
    const deliverFailure = (error: unknown, outcome: "threw" | "rejected"): void => {
      console.error(`[witcode-shell] platform event handler ${outcome} for ${eventName}`, error);
      if (!responseBridge) return;
      const requestId = readResponseRequestId();
      if (!requestId) return;
      const message = errorMessageOf(error).trim() || "platform event handler failed";
      sendRendererResponse({
        event: eventName,
        requestId,
        response: { requestId, success: false, error: message },
      });
    };
    let result: unknown;
    try {
      result = handler(payload);
    } catch (error) {
      deliverFailure(error, "threw");
      return;
    }
    if (responseBridge) {
      Promise.resolve(result).then(
        (value) => {
          deliverResponse(value);
        },
        (error: unknown) => {
          deliverFailure(error, "rejected");
        },
      );
      return;
    }
    // Non-bridge events keep one-way semantics, but thenable detection and Promise handling must
    // stay inside the same isolation as the handler call: a throwing `.then` getter must be
    // reported as a handler throw without escaping the event listener.
    try {
      if (result && typeof (result as PromiseLike<unknown>).then === "function") {
        Promise.resolve(result).catch((error: unknown) => {
          console.error(`[witcode-shell] platform event handler rejected for ${eventName}`, error);
        });
      }
    } catch (error) {
      deliverFailure(error, "threw");
    }
  };

  const bufferEarlyEvent = (subscriptionId: string, payload: unknown): void => {
    let buffer = earlyEvents.get(subscriptionId);
    if (!buffer) {
      while (earlyEvents.size >= MAX_EARLY_SUBSCRIPTIONS) {
        const oldest = earlyEvents.keys().next().value;
        if (oldest === undefined) break;
        earlyEvents.delete(oldest);
      }
      buffer = [];
      earlyEvents.set(subscriptionId, buffer);
    }
    if (buffer.length >= MAX_EARLY_EVENTS_PER_SUBSCRIPTION) {
      buffer.shift();
    }
    buffer.push(payload);
  };

  const ensureEventBridge = (): Promise<EventBridgeAttempt> => {
    if (disposed) return Promise.resolve({ ready: false, error: null });
    if (eventBridgeReady) return eventBridgeReady;
    let attemptRef: Promise<EventBridgeAttempt> | null = null;
    const attempt = (async () => {
      try {
        const unlisten = await listenFn<PlatformEventPayload>(TAURI_PLATFORM_EVENT, (event) => {
          if (disposed) return;
          const parsed = parsePlatformEventPayload(event.payload);
          if (!parsed) {
            console.error("[witcode-shell] ignored malformed witcode://platform-event payload", event.payload);
            return;
          }
          const subscription = subscriptions.get(parsed.subscriptionId);
          if (!subscription) {
            bufferEarlyEvent(parsed.subscriptionId, parsed.payload);
            return;
          }
          invokeHandler(subscription.event, subscription.handler, parsed.payload);
        });
        if (disposed) {
          try {
            await unlisten();
          } catch (error) {
            console.error("[witcode-shell] failed to remove platform event listener", error);
          }
          return { ready: false, error: null };
        }
        eventBridgeUnlisten = unlisten;
        return { ready: true, error: null };
      } catch (error) {
        if (eventBridgeReady === attemptRef) eventBridgeReady = null;
        console.error("[witcode-shell] failed to listen for witcode://platform-event", error);
        return { ready: false, error };
      }
    })();
    attemptRef = attempt;
    eventBridgeReady = attempt;
    return attempt;
  };

  const callPlatformMethod = async (method: string, args: unknown[]): Promise<unknown> => {
    try {
      return await invokeFn("witcode_platform_call", { method, args });
    } catch (error) {
      throw normalizePlatformError(method, error);
    }
  };

  const primeDeviceId = async (): Promise<string | null> => {
    const explicit = options.deviceId?.trim();
    if (explicit) {
      deviceIdCache.value = explicit;
      return explicit;
    }
    try {
      const result = await callPlatformMethod("getDeviceId", []);
      const resolved = typeof result === "string" ? result.trim() : "";
      if (resolved.length === 0) {
        console.warn("[witcode-shell] witcode_platform_call getDeviceId returned an invalid device id", result);
        return null;
      }
      deviceIdCache.value = resolved;
      try {
        globalThis.localStorage?.setItem(DEVICE_ID_STORAGE_KEY, resolved);
      } catch {
        // localStorage may be unavailable; the in-memory cache still holds the Rust id.
      }
      return resolved;
    } catch (error) {
      console.warn(
        "[witcode-shell] failed to resolve Rust device id; falling back to local device id",
        error,
      );
      return null;
    }
  };

  const getMethod = (method: string): ((...args: unknown[]) => unknown) => {
    const cached = methodCache.get(method);
    if (cached) return cached;
    let fn: (...args: unknown[]) => unknown;
    if (SYNC_VOID_PLATFORM_METHODS.has(method)) {
      fn = (...args: unknown[]): void => {
        void callPlatformMethod(method, args).catch((error: unknown) => {
          console.error(`[witcode-shell] platform method ${method} failed`, error);
          recordFailure("sync-void", method, error);
        });
      };
    } else if (method === "getPathForFile") {
      // Tauri WebView does not expose a host path for drag/drop File objects; the Rust
      // `getPathForFile` action also returns `null` for the same reason.
      fn = (): string | null => null;
    } else if (method === "getWindowControlsOverlayMetrics") {
      // No Electron windowControlsOverlay in Tauri (Rust also returns Null); callers use
      // their safe defaults.
      fn = (): null => null;
    } else if (method === "browserViewLoadUrl") {
      // After the Rust bridge admits and navigates the guest, tell the browser placeholder so
      // it updates getURL() and emits did-navigate / loading lifecycle events. When Rust reports
      // the resolved URL (e.g. main-signed witcode-html preview), surface that instead of the input.
      fn = async (...args: unknown[]): Promise<void> => {
        const payload = args[0] as { webContentsId?: unknown; url?: unknown } | undefined;
        const result = await callPlatformMethod(method, args);
        if (
          payload &&
          typeof payload.webContentsId === "number" &&
          typeof payload.url === "string"
        ) {
          notifyBrowserPlaceholderNavigated(
            payload.webContentsId,
            readBrowserViewNavigatedUrl(result, payload.url),
          );
        }
      };
    } else if (method === "captureBrowserGuestPage") {
      fn = async (...args: unknown[]): Promise<unknown> =>
        normalizeCaptureBrowserGuestPageResult(await callPlatformMethod(method, args));
    } else if (method === "printPageToPdf") {
      fn = async (...args: unknown[]): Promise<PrintPageToPdfResult> =>
        normalizePrintPageToPdfResult(await callPlatformMethod(method, args));
    } else if (method === "getComputerUsername") {
      fn = async (...args: unknown[]): Promise<string> => {
        const result = await callPlatformMethod(method, args);
        return typeof result === "string" ? result : "";
      };
    } else if (method === "bindRemoteWorkspaceSessionContext") {
      fn = async (...args: unknown[]): Promise<BindRemoteWorkspaceSessionContextResult> =>
        normalizeBindRemoteWorkspaceSessionContextResult(
          await callPlatformMethod(method, args),
        );
    } else {
      fn = (...args: unknown[]): Promise<unknown> => callPlatformMethod(method, args);
    }
    methodCache.set(method, fn);
    return fn;
  };

  const getSubscriptionMethod = (eventName: string): ((...args: unknown[]) => () => void) => {
    const cached = subscriptionMethodCache.get(eventName);
    if (cached) return cached;
    const fn = (...args: unknown[]): (() => void) => {
      let handler: PlatformEventHandler | null = null;
      const forwardedArgs: unknown[] = [];
      for (const arg of args) {
        if (handler === null && typeof arg === "function") {
          handler = arg as PlatformEventHandler;
        } else {
          forwardedArgs.push(arg);
        }
      }
      if (!handler) {
        console.error(`[witcode-shell] ${eventName} called without a handler function`);
        return () => {};
      }
      if (forwardedArgs.length > 0) {
        // All current IPlatformService subscription methods only accept a handler; any
        // extra args are forwarded and logged so they are never silently dropped.
        console.warn(`[witcode-shell] ${eventName} received extra arguments`, forwardedArgs);
      }
      const rawDispose = createPlatformSubscription(eventName, handler, forwardedArgs, {
        invokeFn,
        ensureEventBridge,
        subscriptions,
        earlyEvents,
        invokeHandler,
        trackUnsubscribe: (pending) => {
          pendingUnsubscribes.add(pending);
          void pending.finally(() => {
            pendingUnsubscribes.delete(pending);
          });
        },
        isDisposed: () => disposed,
        reportFailure: (error) => {
          recordFailure("subscription", eventName, error);
        },
      });
      const trackedDispose = (): void => {
        activeSubscriptionDisposers.delete(trackedDispose);
        rawDispose();
      };
      activeSubscriptionDisposers.add(trackedDispose);
      return trackedDispose;
    };
    subscriptionMethodCache.set(eventName, fn);
    return fn;
  };

  const sandboxHost = new PluginSandboxHost({
    invoke: invokeFn,
    listen: listenFn,
    onConnectionLost: (failure) => {
      console.error("[witcode-shell] plugin-ui hub peer connection lost", failure.error);
      recordFailure("peer-start", "plugin-ui", failure.error);
      peerDiagnostics["plugin-ui"].status = sandboxHost.peerStatus;
    },
  });
  // G8 B1: browser placeholders report their CSS-pixel rect through the sandbox host object that
  // `installSandboxWebviewElement` already receives from the shell entrypoint.
  attachBrowserPlaceholderBridge(sandboxHost, {
    updateViewport: (payload) => callPlatformMethod("browserViewUpdateViewport", [payload]),
  });
  const sessionPeer = new SessionMentionPeer({
    invoke: invokeFn,
    listen: listenFn,
    onConnectionLost: (failure) => {
      console.error("[witcode-shell] session-agent hub peer connection lost", failure.error);
      recordFailure("peer-start", "session-agent", failure.error);
      peerDiagnostics["session-agent"].status = sessionPeer.status;
    },
  });

  const startPluginUiPeer = async (
    listSurfaces?: PluginUiSurfaceLister | null,
  ): Promise<HubPeerStatus | null> => {
    if (disposed) {
      const error = new Error("cannot connect the plugin-ui hub peer after dispose");
      console.error("[witcode-shell] cannot connect the plugin-ui hub peer after dispose");
      recordFailure("peer-start", "plugin-ui", error);
      peerDiagnostics["plugin-ui"].status = sandboxHost.peerStatus;
      return null;
    }
    try {
      if (listSurfaces !== undefined) sandboxHost.bindSurfaceLister(listSurfaces);
      const status = await sandboxHost.start();
      peerDiagnostics["plugin-ui"] = { status: { ...status }, lastFailure: null };
      return status;
    } catch (error) {
      console.error("[witcode-shell] failed to connect the plugin-ui hub peer", error);
      recordFailure("peer-start", "plugin-ui", error);
      peerDiagnostics["plugin-ui"].status = sandboxHost.peerStatus;
      return null;
    }
  };

  const startSessionPeer = async (): Promise<HubPeerStatus | null> => {
    if (disposed) {
      const error = new Error("cannot connect the session-agent hub peer after dispose");
      console.error("[witcode-shell] cannot connect the session-agent hub peer after dispose");
      recordFailure("peer-start", "session-agent", error);
      peerDiagnostics["session-agent"].status = sessionPeer.status;
      return null;
    }
    try {
      const status = await sessionPeer.start();
      peerDiagnostics["session-agent"] = { status: { ...status }, lastFailure: null };
      return status;
    } catch (error) {
      console.error("[witcode-shell] failed to connect the session-agent hub peer", error);
      recordFailure("peer-start", "session-agent", error);
      peerDiagnostics["session-agent"].status = sessionPeer.status;
      return null;
    }
  };

  const dispose = (): Promise<void> => {
    if (disposePromise) return disposePromise;
    disposed = true;
    disposePromise = (async () => {
      await sandboxHost.dispose().catch((error: unknown) => {
        console.error("[witcode-shell] failed to dispose the plugin sandbox host", error);
        recordFailure("dispose", "plugin-ui", error);
      });
      await sessionPeer.dispose().catch((error: unknown) => {
        console.error("[witcode-shell] failed to dispose the session-agent hub peer", error);
        recordFailure("dispose", "session-agent", error);
      });
      for (const disposeSubscription of [...activeSubscriptionDisposers]) {
        disposeSubscription();
      }
      activeSubscriptionDisposers.clear();
      const unlisten = eventBridgeUnlisten;
      eventBridgeUnlisten = null;
      eventBridgeReady = null;
      if (unlisten) {
        try {
          await unlisten();
        } catch (error) {
          console.error("[witcode-shell] failed to remove platform event listener", error);
          recordFailure("dispose", "platform-event-listener", error);
        }
      }
      if (pendingUnsubscribes.size > 0) {
        await Promise.allSettled([...pendingUnsubscribes]);
      }
      peerDiagnostics["plugin-ui"].status = sandboxHost.peerStatus;
      peerDiagnostics["session-agent"].status = sessionPeer.status;
    })();
    return disposePromise;
  };

  const overrides: Record<string, unknown> = {
    // Desktop plugin-ui peer + sandbox document relay (see ui/shell/CONTRACT.md).
    pluginSandbox: sandboxHost,
    // G9: microphone system permission bridge. Windows reads real registry consent state;
    // resetAccess honestly reports `failed` outside macOS; openSettings opens fixed settings URIs.
    microphone: {
      ensureAccess: (): Promise<MicrophoneAccessResult> =>
        callPlatformMethod("microphoneEnsureAccess", []) as Promise<MicrophoneAccessResult>,
      resetAccess: (): Promise<MicrophoneAccessResetResult> =>
        callPlatformMethod("microphoneResetAccess", []) as Promise<MicrophoneAccessResetResult>,
      openSettings: (target: MicrophoneSettingsTarget): Promise<boolean> =>
        callPlatformMethod("microphoneOpenSettings", [target]) as Promise<boolean>,
    },
    // Capabilities not provided by the platform bridge stay explicitly unavailable.
    createLocalMediaPreviewUrl: undefined,
    // Native dialogs (`selectFile` / `selectDirectory` / multi-select) and local file
    // openers (`openExternalFile` with executable confirmation, `openInFileManager`) are
    // implemented by the Rust platform bridge.
    canOpenLocalFiles: true,
    canSelectFilePath: true,
    // Synchronous UI hint: Vite `import.meta.env.DEV` (build-time flag). The Rust
    // `isLocalDevelopmentRuntime` action returns `cfg!(debug_assertions)`; the two can differ for
    // mismatched debug binary/production assets. This value only toggles dev-only UI affordances
    // (e.g. showing the `server` remote kind) and is never a security gate — see CONTRACT.md §2.
    isLocalDevelopmentRuntime:
      options.isLocalDevelopmentRuntime ?? import.meta.env.DEV === true,
    // G9 L2: this desktop shell does not implement the macOS TCC/Helper permission onboarding
    // panel on any platform. The bridge actions exist and honestly return `{ success: false }`,
    // but UI capability probes must not treat onboarding as available (see cuaPlatform.ts).
    cuaPermissionOnboardingSupported: false,
    getDeviceId: (): string => readOrCreateDeviceId(options.deviceId, deviceIdCache),
  };

  const control: TauriPlatformControl = {
    primeDeviceId,
    startPluginUiPeer,
    startSessionPeer,
    dispose,
    getDiagnostics: snapshotDiagnostics,
  };

  const target: Record<PropertyKey, unknown> = {
    ...overrides,
    [PLATFORM_CONTROL_SYMBOL]: control,
  };

  return new Proxy(target, {
    get(currentTarget, property, receiver) {
      if (typeof property !== "string") {
        return Reflect.get(currentTarget, property, receiver);
      }
      if (Object.prototype.hasOwnProperty.call(currentTarget, property)) {
        return Reflect.get(currentTarget, property, receiver);
      }
      if (NON_MEMBER_PROPERTIES.has(property)) return undefined;
      if (/^on[A-Z]/.test(property)) {
        return isPlatformEventImplemented(property)
          ? getSubscriptionMethod(property)
          : undefined;
      }
      if (!isPlatformMethodImplemented(property)) return undefined;
      return getMethod(property);
    },
  }) as unknown as IPlatformService;
}
