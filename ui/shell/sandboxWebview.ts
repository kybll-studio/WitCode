import type { PluginSandboxTransportPort } from "@witcode/shared/mcp-apps";
import type { SandboxFrameDescriptor, SandboxFrameHost } from "./pluginSandbox.js";

/**
 * Tauri implementation of the Electron-style webview element used by
 * `ui/src/plugin-ui/adapters/pluginUiPagePlane.ts` and the embedded browser view.
 *
 * The custom element is registered as `<witcode-webview>` (`SANDBOX_WEBVIEW_TAG`) because the
 * HTML custom element spec requires a hyphen in the name: Electron's `<webview>` tag cannot be
 * passed to `customElements.define` (real WebView2 throws a SyntaxError, which used to abort
 * shell bootstrap). Every Tauri DOM creation point renders `<witcode-webview>`.
 *
 * Tauri has no guest webview element. Two modes exist:
 *
 * 1. Sandbox shell URL: renders an iframe with a locked-down sandbox (no
 *    `allow-same-origin`) and relays the relay shell's lifecycle messages as
 *    `dom-ready`, `did-frame-finish-load` and `did-start-navigation` events plus one
 *    `MessageChannel` port to `PluginSandboxHost.onPorts`.
 * 2. Browser placeholder (G8 B1): when a non-sandbox `<witcode-webview>` lives inside a browser tab
 *    (nearest ancestor carries `data-browser-use-tab-id`), the element stays empty and acts as a
 *    geometry/URL placeholder for the native WebView2 child managed by Rust. It installs only the
 *    Electron-compatible state/geometry methods it can answer truthfully as own instance
 *    properties (never on the prototype), reports its throttled CSS-pixel rect to the platform
 *    bridge (`browserViewUpdateViewport` with an extra `rect` field) and announces
 *    `did-attach` / `dom-ready`.
 *
 *    Navigation/history/reload/DevTools/zoom/print actions are intentionally absent: the renderer
 *    cannot perform them on a native child view and must capability-probe or route through the
 *    platform bridge (Q5-1e). `canGoBack` / `canGoForward` truthfully report `false`, and
 *    `executeJavaScript` explicitly rejects instead of silently succeeding.
 *
 * Any other `<witcode-webview>` (neither sandbox shell nor browser tab descendant) stays inert and
 * gets no `getWebContentsId` / `executeJavaScript`, preserving the Electron-only "unsupported"
 * branch of plugins and other panes.
 */

/**
 * Registered custom element name. The HTML custom element spec requires a hyphen in the name;
 * `customElements.define("webview", ...)` throws in real WebView2.
 */
export const SANDBOX_WEBVIEW_TAG = "witcode-webview";

const SHELL_MESSAGE_CHANNEL = "witcode-sandbox";
const OUTER_SANDBOX =
  "allow-scripts allow-forms allow-popups allow-modals allow-pointer-lock";
const PORT_CONNECT_RETRY_MS = 2_000;
const PORT_CONNECT_MAX_RETRIES = 3;

export const OUTER_SANDBOX_ATTRIBUTE = OUTER_SANDBOX;

/** Default throttle window for placeholder geometry reports (leading + trailing). */
export const BROWSER_PLACEHOLDER_THROTTLE_MS = 80;

/** Delay before retrying a viewport report that the platform bridge rejected. */
export const BROWSER_PLACEHOLDER_RETRY_MS = 500;
/** Maximum consecutive retry attempts for one unchanged rect after failures. */
export const BROWSER_PLACEHOLDER_MAX_RETRIES = 5;

export function isSandboxShellUrl(url: string): boolean {
  return /^(?:http:\/\/witcode-sandbox\.localhost|witcode-sandbox:\/\/localhost)\/sandbox\//.test(
    url,
  );
}

// ---- Browser placeholder bridge contract ------------------------------------------------

/** CSS-pixel rect of the placeholder relative to the host window's webview viewport. */
export interface BrowserPlaceholderRect {
  x: number;
  y: number;
  width: number;
  height: number;
  visible: boolean;
}

/** Payload accepted by the Rust `browserViewUpdateViewport` B1 geometry extension. */
export interface BrowserPlaceholderViewportPayload {
  tabId: string;
  rect: BrowserPlaceholderRect;
}

/** Shell bridge used by the placeholder to talk to the Tauri platform layer. */
export interface BrowserPlaceholderBridge {
  updateViewport(payload: BrowserPlaceholderViewportPayload): unknown;
}

const BROWSER_PLACEHOLDER_BRIDGE = Symbol("witcode.browserPlaceholderBridge");

/**
 * Attaches the browser placeholder bridge to a `PluginSandboxHost` instance (the object passed to
 * `installSandboxWebviewElement` by the shell entrypoint) without changing the sandbox host class.
 */
export function attachBrowserPlaceholderBridge(
  host: object,
  bridge: BrowserPlaceholderBridge,
): void {
  (host as Record<PropertyKey, unknown>)[BROWSER_PLACEHOLDER_BRIDGE] = bridge;
}

export function getBrowserPlaceholderBridge(host: unknown): BrowserPlaceholderBridge | null {
  if (typeof host !== "object" || host === null) return null;
  const bridge = (host as Record<PropertyKey, unknown>)[BROWSER_PLACEHOLDER_BRIDGE];
  if (typeof bridge !== "object" || bridge === null) return null;
  const updateViewport = (bridge as { updateViewport?: unknown }).updateViewport;
  return typeof updateViewport === "function"
    ? (bridge as BrowserPlaceholderBridge)
    : null;
}

/**
 * Deterministic synthetic `webContentsId` for a logical tab id (FNV-1a 32-bit, positive and
 * non-zero). The Electron renderer only requires a stable integer > 0 to identify its guest.
 */
export function syntheticWebContentsId(tabId: string): number {
  let hash = 0x811c9dc5;
  for (let index = 0; index < tabId.length; index += 1) {
    hash ^= tabId.charCodeAt(index);
    hash = Math.imul(hash, 0x01000193);
  }
  const id = hash & 0x7fffffff;
  return id === 0 ? 1 : id;
}

export function placeholderRectKey(rect: BrowserPlaceholderRect): string {
  return `${rect.x},${rect.y},${rect.width},${rect.height},${rect.visible ? 1 : 0}`;
}

const HIDDEN_PLACEHOLDER_RECT: BrowserPlaceholderRect = {
  x: 0,
  y: 0,
  width: 0,
  height: 0,
  visible: false,
};

export interface BrowserPlaceholderMeasurement {
  x: number;
  y: number;
  width: number;
  height: number;
  visible: boolean;
}

/** Rounds a raw measurement to integer CSS pixels and collapses hidden/empty rects. */
export function normalizePlaceholderMeasurement(
  raw: BrowserPlaceholderMeasurement,
): BrowserPlaceholderRect {
  if (!raw.visible) {
    return { ...HIDDEN_PLACEHOLDER_RECT };
  }
  const x = Math.round(raw.x) || 0;
  const y = Math.round(raw.y) || 0;
  const width = Math.max(0, Math.round(raw.width)) || 0;
  const height = Math.max(0, Math.round(raw.height)) || 0;
  if (width === 0 || height === 0) {
    return { ...HIDDEN_PLACEHOLDER_RECT };
  }
  return { x, y, width, height, visible: true };
}

export interface BrowserPlaceholderReporterOptions {
  tabId: string;
  bridge: BrowserPlaceholderBridge | null;
  measure: () => BrowserPlaceholderMeasurement;
  throttleMs?: number;
  retryMs?: number;
  now?: () => number;
  setTimer?: (handler: () => void, ms: number) => unknown;
  clearTimer?: (handle: unknown) => void;
}

/**
 * Throttled (leading + trailing) geometry reporter. It never schedules a timer until the rect
 * actually changes (lazy) and deduplicates identical rects only after the bridge accepted them:
 * a rejected or thrown first report is retried (bounded) with the same rect instead of being lost.
 * It never lets transport failures escape as unhandled rejections and reports a hidden rect on
 * `dispose(true)`.
 */
export class BrowserPlaceholderReporter {
  private readonly tabId: string;
  private readonly bridge: BrowserPlaceholderBridge | null;
  private readonly measure: () => BrowserPlaceholderMeasurement;
  private readonly throttleMs: number;
  private readonly retryMs: number;
  private readonly now: () => number;
  private readonly setTimer: (handler: () => void, ms: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  /** Key of the last rect the bridge accepted; identical measurements are deduplicated. */
  private lastSentKey: string | null = null;
  /** Key of the last rect attempted (used to reset retry budget when geometry changes). */
  private lastAttemptedKey: string | null = null;
  private lastSentAt = -Infinity;
  private pending: BrowserPlaceholderRect | null = null;
  private timer: unknown = null;
  private retryTimer: unknown = null;
  private retryFailureCount = 0;
  private sendSeq = 0;
  private disposed = false;

  constructor(options: BrowserPlaceholderReporterOptions) {
    this.tabId = options.tabId;
    this.bridge = options.bridge;
    this.measure = options.measure;
    this.throttleMs = options.throttleMs ?? BROWSER_PLACEHOLDER_THROTTLE_MS;
    this.retryMs = options.retryMs ?? BROWSER_PLACEHOLDER_RETRY_MS;
    this.now = options.now ?? (() => Date.now());
    this.setTimer =
      options.setTimer ??
      ((handler, ms) => globalThis.setTimeout(handler, ms) as unknown);
    this.clearTimer =
      options.clearTimer ??
      ((handle) => globalThis.clearTimeout(handle as ReturnType<typeof setTimeout>));
  }

  /** Measures and reports the placeholder rect, throttling bursts of changes. */
  report(): void {
    if (this.disposed) return;
    const rect = normalizePlaceholderMeasurement(this.measure());
    const key = placeholderRectKey(rect);
    if (key === this.lastSentKey) {
      this.pending = null;
      return;
    }
    const elapsed = this.now() - this.lastSentAt;
    if (elapsed >= this.throttleMs) {
      this.pending = null;
      this.send(rect);
      return;
    }
    this.pending = rect;
    if (this.timer === null) {
      const delay = Math.max(0, this.throttleMs - elapsed);
      this.timer = this.setTimer(() => {
        this.timer = null;
        if (this.disposed || this.pending === null) return;
        const next = this.pending;
        this.pending = null;
        if (placeholderRectKey(next) === this.lastSentKey) return;
        this.send(next);
      }, delay);
    }
  }

  /** Stops reporting and (by default) reports the placeholder as hidden once. */
  dispose(reportHidden = true): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.timer !== null) {
      this.clearTimer(this.timer);
      this.timer = null;
    }
    this.clearRetryTimer();
    this.pending = null;
    if (!reportHidden) return;
    if (placeholderRectKey(HIDDEN_PLACEHOLDER_RECT) === this.lastSentKey) return;
    if (!this.bridge) return;
    this.send({ ...HIDDEN_PLACEHOLDER_RECT });
  }

  private send(rect: BrowserPlaceholderRect): void {
    if (!this.bridge) return;
    const key = placeholderRectKey(rect);
    if (this.lastAttemptedKey !== key) {
      this.lastAttemptedKey = key;
      this.retryFailureCount = 0;
    }
    const token = ++this.sendSeq;
    this.lastSentAt = this.now();
    let result: unknown;
    try {
      result = this.bridge.updateViewport({ tabId: this.tabId, rect });
      if (result && typeof (result as PromiseLike<unknown>).then === "function") {
        void Promise.resolve(result).then(
          () => this.handleSendSuccess(key, token),
          () => this.handleSendFailure(token),
        );
      } else {
        this.handleSendSuccess(key, token);
      }
    } catch {
      this.handleSendFailure(token);
    }
  }

  private handleSendSuccess(key: string, token: number): void {
    if (token !== this.sendSeq) return;
    this.lastSentKey = key;
    this.retryFailureCount = 0;
    this.clearRetryTimer();
  }

  private handleSendFailure(token: number): void {
    if (this.disposed || token !== this.sendSeq) return;
    if (this.retryFailureCount >= BROWSER_PLACEHOLDER_MAX_RETRIES) return;
    this.retryFailureCount += 1;
    if (this.retryTimer !== null) return;
    this.retryTimer = this.setTimer(() => {
      this.retryTimer = null;
      if (this.disposed) return;
      this.report();
    }, this.retryMs);
  }

  private clearRetryTimer(): void {
    if (this.retryTimer !== null) {
      this.clearTimer(this.retryTimer);
      this.retryTimer = null;
    }
  }
}

// ---- Placeholder guest registry (navigation notifications) ------------------------------

export interface BrowserPlaceholderGuest {
  readonly webContentsId: number;
  onNavigate?: (url: string) => void;
}

const placeholderGuests = new Map<number, BrowserPlaceholderGuest>();

export function registerBrowserPlaceholderGuest(guest: BrowserPlaceholderGuest): () => void {
  placeholderGuests.set(guest.webContentsId, guest);
  return () => {
    if (placeholderGuests.get(guest.webContentsId) === guest) {
      placeholderGuests.delete(guest.webContentsId);
    }
  };
}

/**
 * Called by the Tauri platform layer after `browserViewLoadUrl` succeeds so the placeholder
 * element can update its `getURL()` state and emit `did-start-loading` / `did-navigate` /
 * `did-stop-loading`.
 */
export function notifyBrowserPlaceholderNavigated(webContentsId: number, url: string): void {
  const guest = placeholderGuests.get(webContentsId);
  guest?.onNavigate?.(url);
}

/**
 * Methods the Tauri browser placeholder answers truthfully. Actions the placeholder cannot
 * perform (goBack/goForward/reload/openDevTools/stop/setZoomFactor/printToPDF) are deliberately
 * omitted so `typeof webview.x === "function"` capability probes stay accurate.
 */
export const BROWSER_PLACEHOLDER_METHOD_NAMES = [
  "getWebContentsId",
  "getURL",
  "getTitle",
  "canGoBack",
  "canGoForward",
  "executeJavaScript",
] as const;

/** Adapts `MessagePort` to the narrower transport shape shared with Electron. */
class MessagePortTransport implements PluginSandboxTransportPort {
  constructor(private readonly port: MessagePort) {}

  postMessage(message: unknown): void {
    this.port.postMessage(message);
  }

  get onmessage(): ((event: { data: unknown }) => void) | null {
    return this.port.onmessage as unknown as ((event: { data: unknown }) => void) | null;
  }

  set onmessage(handler: ((event: { data: unknown }) => void) | null) {
    this.port.onmessage = handler as unknown as typeof this.port.onmessage;
  }

  start(): void {
    this.port.start();
  }

  close(): void {
    this.port.close();
  }
}

let currentHost: SandboxFrameHost | null = null;
let elementInstalled = false;

/**
 * Installs the `<witcode-webview>` custom element (once) and points it at `host`.
 * Returns `false` when the runtime has no custom element support (tests/SSR) or when
 * `customElements.define` rejects the registration; registration failures never throw so the
 * shell entrypoint can still mount the UI.
 */
export function installSandboxWebviewElement(host: SandboxFrameHost): boolean {
  currentHost = host;
  if (
    typeof HTMLElement === "undefined" ||
    typeof customElements === "undefined" ||
    typeof document === "undefined"
  ) {
    return false;
  }
  if (elementInstalled || customElements.get(SANDBOX_WEBVIEW_TAG)) return true;

  class SandboxWebviewElement extends HTMLElement {
    static get observedAttributes(): string[] {
      return ["src", "partition", "class", "style", "hidden", "data-tab-id"];
    }

    private stage: ShadowRoot | null = null;
    private frame: HTMLIFrameElement | null = null;
    private descriptor: SandboxFrameDescriptor | null = null;
    private port: MessagePort | null = null;
    private portConfirmed = false;
    private portRetries = 0;
    private retryTimer: number | null = null;
    private readyDispatched = false;
    private crashed = false;

    // Browser placeholder state (G8 B1).
    private placeholderActive = false;
    private placeholderTabId: string | null = null;
    private placeholderWebContentsId: number | null = null;
    private placeholderUrl = "about:blank";
    private placeholderTitle = "";
    private placeholderReporter: BrowserPlaceholderReporter | null = null;
    private placeholderResizeObserver: ResizeObserver | null = null;
    private placeholderIntersectionObserver: IntersectionObserver | null = null;
    private placeholderUnregisterGuest: (() => void) | null = null;
    private placeholderInitialFrame: number | null = null;
    private placeholderInitialTimer: number | null = null;

    private messageListener = (event: MessageEvent): void => {
      this.handleShellMessage(event);
    };
    private frameErrorListener = (): void => {
      this.reportCrash();
    };
    private gestureListener = (): void => {
      if (this.descriptor) currentHost?.noteSandboxInteraction(this.descriptor.sandboxId);
    };
    private iframeFocusListener = (): void => {
      if (this.descriptor) currentHost?.noteSandboxInteraction(this.descriptor.sandboxId);
    };
    private placeholderViewportListener = (): void => {
      this.placeholderReporter?.report();
    };

    connectedCallback(): void {
      this.sync();
    }

    disconnectedCallback(): void {
      this.teardownPlaceholder();
      this.teardown();
    }

    attributeChangedCallback(name: string, _oldValue: string | null, newValue: string | null): void {
      if (!this.isConnected) return;
      if (name === "src" && this.placeholderActive && !isSandboxShellUrl(newValue ?? "")) {
        // Placeholder mode: `src` is informational only (navigation goes through
        // browserViewLoadUrl and removing the attribute must not tear the placeholder down).
        return;
      }
      if (name === "src" || name === "data-tab-id") {
        this.sync();
        return;
      }
      if (this.placeholderActive) this.placeholderReporter?.report();
    }

    /** Required by pluginUiPagePlane's retained-move guard. */
    connectedMoveCallback(): void {
      // The host element moves in the DOM; the iframe moves with it.
    }

    focus(options?: FocusOptions): void {
      if (this.frame) this.frame.focus(options);
      else super.focus(options);
    }

    private resolvePlaceholderTabId(): string | null {
      const own = this.getAttribute("data-tab-id")?.trim();
      if (own) return own;
      const owner = this.closest("[data-browser-use-tab-id]");
      const tabId = owner?.getAttribute("data-browser-use-tab-id")?.trim();
      return tabId ? tabId : null;
    }

    private sync(): void {
      const src = this.getAttribute("src");
      const descriptor =
        src && currentHost && isSandboxShellUrl(src)
          ? currentHost.resolveSandboxFrame(src)
          : null;
      if (!descriptor) {
        this.teardown();
        const tabId = this.resolvePlaceholderTabId();
        if (this.placeholderActive) {
          if (this.placeholderTabId === tabId) {
            this.placeholderReporter?.report();
            return;
          }
          this.teardownPlaceholder();
        }
        if (tabId) this.setupPlaceholder(tabId);
        return;
      }
      this.teardownPlaceholder();
      if (this.frame && this.descriptor && descriptor) {
        if (
          this.descriptor.shellUrl === descriptor.shellUrl &&
          this.descriptor.initId === descriptor.initId
        ) {
          return;
        }
      }
      this.teardown();
      if (!descriptor) return;
      this.descriptor = descriptor;
      this.readyDispatched = false;
      this.crashed = false;
      this.portRetries = 0;
      if (!this.stage) this.stage = this.attachShadow({ mode: "open" });
      const style = document.createElement("style");
      style.textContent =
        ":host{display:block;width:100%;height:100%}iframe{display:block;width:100%;height:100%;border:0;background:transparent}";
      const frame = document.createElement("iframe");
      frame.title = "Plugin UI";
      frame.setAttribute("sandbox", OUTER_SANDBOX);
      if (descriptor.allow) frame.setAttribute("allow", descriptor.allow);
      frame.setAttribute("referrerpolicy", "no-referrer");
      frame.src = descriptor.shellUrl;
      frame.addEventListener("error", this.frameErrorListener);
      frame.addEventListener("focus", this.iframeFocusListener);
      this.stage.replaceChildren(style, frame);
      this.frame = frame;
      window.addEventListener("message", this.messageListener);
      this.addEventListener("pointerdown", this.gestureListener, true);
      this.addEventListener("keydown", this.gestureListener, true);
    }

    // ---- Browser placeholder mode ---------------------------------------------------------

    private setupPlaceholder(tabId: string): void {
      const webContentsId = syntheticWebContentsId(tabId);
      this.placeholderActive = true;
      this.placeholderTabId = tabId;
      this.placeholderWebContentsId = webContentsId;
      const rawSrc = this.getAttribute("src")?.trim() ?? "";
      this.placeholderUrl = /^(?:https?:\/\/|about:blank$)/i.test(rawSrc)
        ? rawSrc
        : "about:blank";
      this.placeholderTitle = "";

      this.installPlaceholderMethods();
      this.placeholderUnregisterGuest = registerBrowserPlaceholderGuest({
        webContentsId,
        onNavigate: (url) => this.handlePlaceholderNavigate(url),
      });
      this.placeholderReporter = new BrowserPlaceholderReporter({
        tabId,
        bridge: currentHost ? getBrowserPlaceholderBridge(currentHost) : null,
        measure: () => this.measurePlaceholder(),
      });

      if (typeof ResizeObserver !== "undefined") {
        this.placeholderResizeObserver = new ResizeObserver(() => {
          this.placeholderReporter?.report();
        });
        this.placeholderResizeObserver.observe(this);
      }
      if (typeof IntersectionObserver !== "undefined") {
        this.placeholderIntersectionObserver = new IntersectionObserver(() => {
          this.placeholderReporter?.report();
        });
        this.placeholderIntersectionObserver.observe(this);
      }
      window.addEventListener("resize", this.placeholderViewportListener);
      window.addEventListener("scroll", this.placeholderViewportListener, true);

      // did-attach / dom-ready fire after the renderer had a chance to attach its listeners
      // (ref callback -> state update -> effects). requestAnimationFrame runs after passive
      // effects in the browser; the timer fallback covers non-frame environments.
      const emitInitialEvents = (): void => {
        this.placeholderInitialFrame = null;
        this.placeholderInitialTimer = null;
        if (!this.placeholderActive) return;
        this.placeholderReporter?.report();
        this.dispatchEvent(new Event("did-attach"));
        this.dispatchEvent(new Event("dom-ready"));
      };
      if (typeof requestAnimationFrame === "function") {
        this.placeholderInitialFrame = requestAnimationFrame(emitInitialEvents);
      } else {
        this.placeholderInitialTimer = globalThis.setTimeout(emitInitialEvents, 0) as unknown as number;
      }
      this.placeholderReporter.report();
    }

    private teardownPlaceholder(): void {
      if (!this.placeholderActive) return;
      const reporter = this.placeholderReporter;
      this.placeholderActive = false;
      if (this.placeholderInitialFrame !== null && typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(this.placeholderInitialFrame);
      }
      if (this.placeholderInitialTimer !== null) {
        globalThis.clearTimeout(this.placeholderInitialTimer);
      }
      this.placeholderInitialFrame = null;
      this.placeholderInitialTimer = null;
      this.placeholderResizeObserver?.disconnect();
      this.placeholderResizeObserver = null;
      this.placeholderIntersectionObserver?.disconnect();
      this.placeholderIntersectionObserver = null;
      window.removeEventListener("resize", this.placeholderViewportListener);
      window.removeEventListener("scroll", this.placeholderViewportListener, true);
      reporter?.dispose(true);
      this.placeholderReporter = null;
      this.placeholderUnregisterGuest?.();
      this.placeholderUnregisterGuest = null;
      this.removePlaceholderMethods();
      this.placeholderTabId = null;
      this.placeholderWebContentsId = null;
    }

    private measurePlaceholder(): BrowserPlaceholderMeasurement {
      if (!this.isConnected) {
        return { x: 0, y: 0, width: 0, height: 0, visible: false };
      }
      const rect = this.getBoundingClientRect();
      let cssHidden = false;
      if (typeof getComputedStyle === "function") {
        const style = getComputedStyle(this);
        cssHidden = style.display === "none" || style.visibility === "hidden";
      }
      return {
        x: rect.left,
        y: rect.top,
        width: rect.width,
        height: rect.height,
        visible: !cssHidden && rect.width > 0 && rect.height > 0,
      };
    }

    private installPlaceholderMethods(): void {
      const webContentsId = this.placeholderWebContentsId ?? 0;
      const methods: Record<(typeof BROWSER_PLACEHOLDER_METHOD_NAMES)[number], unknown> = {
        getWebContentsId: () => webContentsId,
        getURL: () => this.placeholderUrl,
        getTitle: () => this.placeholderTitle,
        canGoBack: () => false,
        canGoForward: () => false,
        executeJavaScript: () =>
          Promise.reject(
            new Error("executeJavaScript is not available in the Tauri embedded browser placeholder"),
          ),
      };
      for (const name of BROWSER_PLACEHOLDER_METHOD_NAMES) {
        Object.defineProperty(this, name, {
          value: methods[name],
          configurable: true,
          writable: true,
          enumerable: false,
        });
      }
    }

    private removePlaceholderMethods(): void {
      for (const name of BROWSER_PLACEHOLDER_METHOD_NAMES) {
        if (Object.prototype.hasOwnProperty.call(this, name)) {
          delete (this as unknown as Record<string, unknown>)[name];
        }
      }
    }

    private handlePlaceholderNavigate(url: string): void {
      if (!this.placeholderActive) return;
      this.placeholderUrl = url;
      this.dispatchEvent(new Event("did-start-loading"));
      this.dispatchPlaceholderEvent("did-navigate", url);
      this.dispatchEvent(new Event("did-stop-loading"));
    }

    private dispatchPlaceholderEvent(type: string, url: string): void {
      const event = new Event(type);
      Object.defineProperties(event, {
        url: { value: url },
        isMainFrame: { value: true },
      });
      this.dispatchEvent(event);
    }

    // ---- Sandbox iframe mode ---------------------------------------------------------------

    private teardown(): void {
      this.clearRetry();
      window.removeEventListener("message", this.messageListener);
      this.removeEventListener("pointerdown", this.gestureListener, true);
      this.removeEventListener("keydown", this.gestureListener, true);
      if (this.frame) {
        this.frame.removeEventListener("error", this.frameErrorListener);
        this.frame.removeEventListener("focus", this.iframeFocusListener);
        this.frame.remove();
      }
      this.closePort();
      this.stage?.replaceChildren();
      this.frame = null;
      this.descriptor = null;
      this.readyDispatched = false;
      this.crashed = false;
    }

    private handleShellMessage(event: MessageEvent): void {
      if (!this.frame || !this.descriptor) return;
      if (event.source !== this.frame.contentWindow) return;
      const data = event.data as Record<string, unknown> | null;
      if (
        typeof data !== "object" ||
        data === null ||
        data.channel !== SHELL_MESSAGE_CHANNEL ||
        data.sandboxId !== this.descriptor.sandboxId ||
        data.initId !== this.descriptor.initId
      ) {
        return;
      }
      switch (data.type) {
        case "ready":
          if (!this.readyDispatched) {
            this.readyDispatched = true;
            this.dispatchEvent(new Event("dom-ready"));
          }
          this.connectPort();
          break;
        case "port-connected":
          this.portConfirmed = true;
          this.clearRetry();
          this.deliverPort();
          break;
        case "plugin-load":
          this.dispatchFrameEvent("did-frame-finish-load", false);
          break;
        case "plugin-reload":
          // The plugin document reloaded: the host instance must be recreated,
          // exactly like an Electron guest main-frame navigation.
          this.dispatchNavigationEvent("witcode-sandbox:plugin-reload", true);
          break;
        case "content-error":
          this.reportCrash();
          break;
        default:
          break;
      }
    }

    private dispatchFrameEvent(type: string, isMainFrame: boolean): void {
      const event = new Event(type);
      Object.defineProperty(event, "isMainFrame", { value: isMainFrame });
      this.dispatchEvent(event);
    }

    private dispatchNavigationEvent(url: string, isMainFrame: boolean): void {
      const event = new Event("did-start-navigation");
      Object.defineProperties(event, {
        isMainFrame: { value: isMainFrame },
        isInPlace: { value: false },
        url: { value: url },
      });
      this.dispatchEvent(event);
    }

    private reportCrash(): void {
      if (this.crashed) return;
      this.crashed = true;
      this.dispatchEvent(new Event("render-process-gone"));
    }

    private connectPort(): void {
      if (!this.frame?.contentWindow || !this.descriptor) return;
      if (this.port && !this.portConfirmed && this.portRetries < PORT_CONNECT_MAX_RETRIES) {
        return;
      }
      this.closePort();
      const channel = new MessageChannel();
      this.port = channel.port1;
      this.portConfirmed = false;
      try {
        this.frame.contentWindow.postMessage(
          {
            channel: SHELL_MESSAGE_CHANNEL,
            type: "connect",
            sandboxId: this.descriptor.sandboxId,
            initId: this.descriptor.initId,
          },
          "*",
          [channel.port2],
        );
      } catch (error) {
        console.error("[witcode-shell] failed to connect the sandbox port", error);
        this.closePort();
        this.reportCrash();
        return;
      }
      this.scheduleRetry();
    }

    private scheduleRetry(): void {
      this.clearRetry();
      if (this.portRetries >= PORT_CONNECT_MAX_RETRIES) return;
      this.retryTimer = window.setTimeout(() => {
        this.retryTimer = null;
        if (!this.port || this.portConfirmed || !this.isConnected) return;
        this.portRetries += 1;
        this.closePort();
        this.connectPort();
      }, PORT_CONNECT_RETRY_MS);
    }

    private clearRetry(): void {
      if (this.retryTimer !== null) {
        window.clearTimeout(this.retryTimer);
        this.retryTimer = null;
      }
    }

    private deliverPort(): void {
      if (!this.port || !this.descriptor || !currentHost) return;
      const port = this.port;
      this.port = null;
      currentHost.deliverSandboxPort({
        sandboxId: this.descriptor.sandboxId,
        initId: this.descriptor.initId,
        port: new MessagePortTransport(port),
      });
    }

    private closePort(): void {
      this.portConfirmed = false;
      this.clearRetry();
      if (!this.port) return;
      try {
        this.port.close();
      } catch {
        // Port already closed.
      }
      this.port = null;
    }
  }

  try {
    customElements.define(SANDBOX_WEBVIEW_TAG, SandboxWebviewElement);
  } catch (error) {
    console.error(
      `[witcode-shell] failed to register <${SANDBOX_WEBVIEW_TAG}> custom element`,
      error,
    );
    return false;
  }
  elementInstalled = true;
  return true;
}
