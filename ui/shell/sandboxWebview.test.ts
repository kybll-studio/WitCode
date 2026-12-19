import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  attachBrowserPlaceholderBridge,
  BrowserPlaceholderReporter,
  getBrowserPlaceholderBridge,
  installSandboxWebviewElement,
  isSandboxShellUrl,
  normalizePlaceholderMeasurement,
  notifyBrowserPlaceholderNavigated,
  OUTER_SANDBOX_ATTRIBUTE,
  placeholderRectKey,
  registerBrowserPlaceholderGuest,
  SANDBOX_WEBVIEW_TAG,
  syntheticWebContentsId,
  type BrowserPlaceholderMeasurement,
  type BrowserPlaceholderRect,
  type BrowserPlaceholderViewportPayload,
} from "./sandboxWebview.js";

describe("sandbox webview helpers", () => {
  it("recognizes only the registered sandbox shell URLs", () => {
    expect(
      isSandboxShellUrl("witcode-sandbox://localhost/sandbox/sandbox-1/shell?init=1"),
    ).toBe(true);
    expect(
      isSandboxShellUrl("http://witcode-sandbox.localhost/sandbox/sandbox-1/shell?init=1"),
    ).toBe(true);
    expect(isSandboxShellUrl("https://example.test/sandbox/sandbox-1/shell")).toBe(false);
    expect(isSandboxShellUrl("witcode-sandbox://evil/sandbox/sandbox-1/shell")).toBe(false);
    expect(isSandboxShellUrl("")).toBe(false);
  });

  it("locks the relay frame down without allow-same-origin", () => {
    expect(OUTER_SANDBOX_ATTRIBUTE).toContain("allow-scripts");
    expect(OUTER_SANDBOX_ATTRIBUTE).toContain("allow-popups");
    expect(OUTER_SANDBOX_ATTRIBUTE).not.toContain("allow-same-origin");
    expect(SANDBOX_WEBVIEW_TAG).toBe("witcode-webview");
    expect(SANDBOX_WEBVIEW_TAG).toContain("-");
    expect(SANDBOX_WEBVIEW_TAG).toMatch(/^[a-z][a-z0-9._-]*-[a-z0-9._-]*$/);
  });

  it("degrades to a no-op without custom element support", () => {
    const host = {
      resolveSandboxFrame: () => null,
      deliverSandboxPort: () => {},
      noteSandboxInteraction: () => {},
    };
    expect(installSandboxWebviewElement(host)).toBe(false);
    expect(installSandboxWebviewElement(host)).toBe(false);
  });
});

describe("browser placeholder helpers", () => {
  it("derives deterministic positive int32 webContents ids from tab ids", () => {
    const first = syntheticWebContentsId("tab-1");
    expect(first).toBe(syntheticWebContentsId("tab-1"));
    expect(Number.isInteger(first)).toBe(true);
    expect(first).toBeGreaterThan(0);
    expect(first).toBeLessThanOrEqual(0x7fffffff);
    expect(syntheticWebContentsId("tab-2")).not.toBe(first);
    expect(syntheticWebContentsId("")).toBeGreaterThan(0);
    expect(syntheticWebContentsId("x".repeat(256))).toBeGreaterThan(0);
  });

  it("rounds measurements and collapses hidden or empty rects", () => {
    expect(
      normalizePlaceholderMeasurement({ x: 10.4, y: 20.6, width: 399.5, height: 300.2, visible: true }),
    ).toEqual({ x: 10, y: 21, width: 400, height: 300, visible: true });
    expect(
      normalizePlaceholderMeasurement({ x: 10, y: 20, width: 400, height: 300, visible: false }),
    ).toEqual({ x: 0, y: 0, width: 0, height: 0, visible: false });
    expect(
      normalizePlaceholderMeasurement({ x: 10, y: 20, width: 0, height: 300, visible: true }),
    ).toEqual({ x: 0, y: 0, width: 0, height: 0, visible: false });
    expect(
      normalizePlaceholderMeasurement({ x: -5.2, y: -0.4, width: 1, height: 1, visible: true }),
    ).toEqual({ x: -5, y: 0, width: 1, height: 1, visible: true });
    expect(placeholderRectKey({ x: 0, y: 0, width: 0, height: 0, visible: false })).toBe(
      "0,0,0,0,0",
    );
  });

  it("attaches and reads the placeholder bridge without changing the host surface", () => {
    const host = { resolveSandboxFrame: () => null, deliverSandboxPort: () => {}, noteSandboxInteraction: () => {} };
    expect(getBrowserPlaceholderBridge(host)).toBeNull();
    expect(getBrowserPlaceholderBridge(null)).toBeNull();
    const payloads: BrowserPlaceholderViewportPayload[] = [];
    attachBrowserPlaceholderBridge(host, {
      updateViewport: (payload) => payloads.push(payload),
    });
    const bridge = getBrowserPlaceholderBridge(host);
    expect(bridge).not.toBeNull();
    expect(Object.keys(host)).toEqual([
      "resolveSandboxFrame",
      "deliverSandboxPort",
      "noteSandboxInteraction",
    ]);
    bridge!.updateViewport({
      tabId: "tab-1",
      rect: { x: 1, y: 2, width: 3, height: 4, visible: true },
    });
    expect(payloads).toHaveLength(1);
  });

  it("routes navigation notifications to the registered placeholder guest", () => {
    const urls: string[] = [];
    const unregister = registerBrowserPlaceholderGuest({
      webContentsId: 41,
      onNavigate: (url) => urls.push(url),
    });
    notifyBrowserPlaceholderNavigated(41, "https://example.test/a");
    notifyBrowserPlaceholderNavigated(42, "https://example.test/b");
    expect(urls).toEqual(["https://example.test/a"]);
    unregister();
    notifyBrowserPlaceholderNavigated(41, "https://example.test/c");
    expect(urls).toEqual(["https://example.test/a"]);
  });
});

interface FakeTimer {
  handler: () => void;
  ms: number;
  cleared: boolean;
}

function createReporterHarness(initialBridge = true) {
  const clock = { now: 1_000 };
  const timers: FakeTimer[] = [];
  const payloads: BrowserPlaceholderViewportPayload[] = [];
  const bridge = {
    updateViewport: vi.fn((payload: BrowserPlaceholderViewportPayload) => {
      payloads.push(payload);
      return undefined;
    }),
  };
  let measurement: BrowserPlaceholderMeasurement = {
    x: 0,
    y: 0,
    width: 0,
    height: 0,
    visible: false,
  };
  const reporter = new BrowserPlaceholderReporter({
    tabId: "tab-1",
    bridge: initialBridge ? bridge : null,
    throttleMs: 80,
    now: () => clock.now,
    measure: () => measurement,
    setTimer: (handler, ms) => {
      const timer: FakeTimer = { handler, ms, cleared: false };
      timers.push(timer);
      return timer;
    },
    clearTimer: (handle) => {
      if (typeof handle === "object" && handle !== null) {
        (handle as FakeTimer).cleared = true;
      }
    },
  });
  const fireTimers = () => {
    while (timers.length > 0) {
      const timer = timers.shift()!;
      if (!timer.cleared) timer.handler();
    }
  };
  return {
    clock,
    timers,
    payloads,
    bridge,
    reporter,
    setMeasurement: (next: BrowserPlaceholderMeasurement) => {
      measurement = next;
    },
    fireTimers,
  };
}

describe("BrowserPlaceholderReporter", () => {
  const visible: BrowserPlaceholderMeasurement = {
    x: 10,
    y: 20,
    width: 640,
    height: 400,
    visible: true,
  };

  it("sends leading changes immediately, deduplicates and throttles trailing changes", () => {
    const harness = createReporterHarness();
    harness.setMeasurement(visible);
    harness.reporter.report();
    expect(harness.payloads).toEqual([
      { tabId: "tab-1", rect: { x: 10, y: 20, width: 640, height: 400, visible: true } },
    ]);
    // Identical geometry: no send, no timer.
    harness.reporter.report();
    expect(harness.payloads).toHaveLength(1);
    expect(harness.timers).toHaveLength(0);

    // Resize within the throttle window: scheduled as a single trailing timer.
    harness.clock.now = 1_040;
    harness.setMeasurement({ ...visible, width: 500 });
    harness.reporter.report();
    expect(harness.payloads).toHaveLength(1);
    expect(harness.timers).toHaveLength(1);
    expect(harness.timers[0]!.ms).toBe(40);

    // More changes before the timer fires replace the pending rect and reuse the timer.
    harness.clock.now = 1_050;
    harness.setMeasurement({ ...visible, width: 480 });
    harness.reporter.report();
    expect(harness.timers).toHaveLength(1);
    harness.setMeasurement({ ...visible, width: 460 });
    harness.reporter.report();
    expect(harness.timers).toHaveLength(1);

    harness.clock.now = 1_080;
    harness.fireTimers();
    expect(harness.payloads).toEqual([
      { tabId: "tab-1", rect: { x: 10, y: 20, width: 640, height: 400, visible: true } },
      { tabId: "tab-1", rect: { x: 10, y: 20, width: 460, height: 400, visible: true } },
    ]);
    // Nothing pending: no further sends or timers.
    expect(harness.timers).toHaveLength(0);
    harness.reporter.report();
    expect(harness.payloads).toHaveLength(2);
  });

  it("collapses hidden placeholders to a zero rect and skips the trailing timer", () => {
    const harness = createReporterHarness();
    harness.setMeasurement(visible);
    harness.reporter.report();
    harness.clock.now = 1_010;
    harness.setMeasurement({ x: 10, y: 20, width: 0, height: 0, visible: false });
    harness.reporter.report();
    expect(harness.payloads).toHaveLength(1);
    harness.clock.now = 1_080;
    harness.fireTimers();
    expect(harness.payloads[1]).toEqual({
      tabId: "tab-1",
      rect: { x: 0, y: 0, width: 0, height: 0, visible: false },
    });
  });

  it("does not schedule timers or send when no bridge is attached", () => {
    const harness = createReporterHarness(false);
    harness.setMeasurement(visible);
    harness.reporter.report();
    harness.reporter.dispose(true);
    expect(harness.timers).toHaveLength(0);
    expect(harness.payloads).toHaveLength(0);
  });

  it("swallows bridge rejections without unhandled errors", async () => {
    const failing = {
      updateViewport: vi.fn(() => Promise.reject(new Error("bridge down"))),
    };
    const reporter = new BrowserPlaceholderReporter({
      tabId: "tab-1",
      bridge: failing,
      measure: () => visible,
      setTimer: () => null,
      clearTimer: () => {},
    });
    expect(() => reporter.report()).not.toThrow();
    await Promise.resolve();
    expect(failing.updateViewport).toHaveBeenCalledTimes(1);
    reporter.dispose(false);
    // A synchronous throw is swallowed too.
    const throwing = {
      updateViewport: vi.fn(() => {
        throw new Error("boom");
      }),
    };
    const reporter2 = new BrowserPlaceholderReporter({
      tabId: "tab-1",
      bridge: throwing,
      measure: () => visible,
      setTimer: () => null,
      clearTimer: () => {},
    });
    expect(() => reporter2.report()).not.toThrow();
    reporter2.dispose(false);
  });

  it("does not lose the first viewport report when the bridge rejects and retries the same rect", async () => {
    let attempts = 0;
    const calls: BrowserPlaceholderViewportPayload[] = [];
    const timers: FakeTimer[] = [];
    const clock = { now: 1_000 };
    const bridge = {
      updateViewport: vi.fn((payload: BrowserPlaceholderViewportPayload) => {
        calls.push(payload);
        attempts += 1;
        return attempts === 1
          ? Promise.reject(new Error("tab not found"))
          : Promise.resolve();
      }),
    };
    let measurement: BrowserPlaceholderMeasurement = {
      x: 10,
      y: 20,
      width: 640,
      height: 400,
      visible: true,
    };
    const reporter = new BrowserPlaceholderReporter({
      tabId: "tab-1",
      bridge,
      throttleMs: 80,
      retryMs: 50,
      now: () => clock.now,
      measure: () => measurement,
      setTimer: (handler, ms) => {
        const timer: FakeTimer = { handler, ms, cleared: false };
        timers.push(timer);
        return timer;
      },
      clearTimer: (handle) => {
        if (typeof handle === "object" && handle !== null) {
          (handle as FakeTimer).cleared = true;
        }
      },
    });

    reporter.report();
    expect(calls).toHaveLength(1);
    await Promise.resolve();
    await Promise.resolve();
    // The failed report must not commit the dedupe key and must schedule a retry.
    expect(timers).toHaveLength(1);
    expect(timers[0]!.ms).toBe(50);

    clock.now = 1_500;
    timers.shift()!.handler();
    expect(calls).toHaveLength(2);
    expect(calls[1]).toEqual(calls[0]);
    await Promise.resolve();
    await Promise.resolve();

    // Accepted: identical geometry is now deduplicated.
    reporter.report();
    expect(calls).toHaveLength(2);
    // A different geometry still goes through immediately.
    measurement = { x: 10, y: 20, width: 500, height: 400, visible: true };
    clock.now = 2_000;
    reporter.report();
    expect(calls).toHaveLength(3);
    await Promise.resolve();
    reporter.dispose(false);
  });

  it("bounds consecutive retries for a permanently failing bridge", async () => {
    const timers: FakeTimer[] = [];
    const clock = { now: 1_000 };
    let calls = 0;
    const bridge = {
      updateViewport: vi.fn(() => {
        calls += 1;
        return Promise.reject(new Error("still down"));
      }),
    };
    const reporter = new BrowserPlaceholderReporter({
      tabId: "tab-1",
      bridge,
      throttleMs: 0,
      retryMs: 10,
      now: () => clock.now,
      measure: () => visible,
      setTimer: (handler, ms) => {
        const timer: FakeTimer = { handler, ms, cleared: false };
        timers.push(timer);
        return timer;
      },
      clearTimer: (handle) => {
        if (typeof handle === "object" && handle !== null) {
          (handle as FakeTimer).cleared = true;
        }
      },
    });
    reporter.report();
    await Promise.resolve();
    await Promise.resolve();
    let guard = 0;
    while (timers.length > 0 && guard < 20) {
      guard += 1;
      clock.now += 20;
      const timer = timers.shift()!;
      if (!timer.cleared) timer.handler();
      await Promise.resolve();
      await Promise.resolve();
    }
    expect(calls).toBe(1 + 5);
    expect(timers).toHaveLength(0);
    reporter.dispose(false);
  });

  it("reports hidden exactly once on dispose(true) and stops reporting afterwards", () => {
    const harness = createReporterHarness();
    harness.setMeasurement(visible);
    harness.reporter.report();
    harness.clock.now = 1_010;
    harness.setMeasurement({ ...visible, width: 300 });
    harness.reporter.report();
    expect(harness.timers).toHaveLength(1);

    harness.reporter.dispose(true);
    expect(harness.timers[0]!.cleared).toBe(true);
    expect(harness.payloads).toEqual([
      { tabId: "tab-1", rect: { x: 10, y: 20, width: 640, height: 400, visible: true } },
      { tabId: "tab-1", rect: { x: 0, y: 0, width: 0, height: 0, visible: false } },
    ]);
    harness.fireTimers();
    harness.setMeasurement(visible);
    harness.reporter.report();
    harness.reporter.dispose(true);
    expect(harness.payloads).toHaveLength(2);

    // dispose(false) never reports hidden.
    const silent = createReporterHarness();
    silent.setMeasurement(visible);
    silent.reporter.report();
    silent.reporter.dispose(false);
    expect(silent.payloads).toHaveLength(1);
    expect(silent.payloads[0]!.rect.visible).toBe(true);

    // Disposing an already hidden placeholder does not duplicate the hidden report.
    const hidden = createReporterHarness();
    hidden.reporter.dispose(true);
    expect(hidden.payloads).toEqual([
      { tabId: "tab-1", rect: { x: 0, y: 0, width: 0, height: 0, visible: false } },
    ]);
  });
});

describe("sandbox webview custom element registration", () => {
  const host = {
    resolveSandboxFrame: () => null,
    deliverSandboxPort: () => {},
    noteSandboxInteraction: () => {},
  };

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.resetModules();
  });

  it("registers a valid hyphenated custom element name with a strict customElements registry", async () => {
    const registry = new Map<string, CustomElementConstructor>();
    const define = vi.fn((name: string, constructor: CustomElementConstructor) => {
      if (!name.includes("-")) {
        throw new SyntaxError(
          `Failed to execute 'define' on 'CustomElementRegistry': "${name}" is not a valid custom element name`,
        );
      }
      if (registry.has(name)) {
        throw new Error(`the name "${name}" has already been used with this registry`);
      }
      registry.set(name, constructor);
    });
    const get = vi.fn((name: string) => registry.get(name) ?? null);
    vi.stubGlobal("HTMLElement", class FakeHTMLElement {});
    vi.stubGlobal("customElements", { define, get });
    vi.stubGlobal("document", {});
    vi.resetModules();

    const { installSandboxWebviewElement: install } = await import("./sandboxWebview.js");
    expect(install(host)).toBe(true);
    expect(define).toHaveBeenCalledTimes(1);
    expect(define.mock.calls[0]?.[0]).toBe(SANDBOX_WEBVIEW_TAG);
    expect(typeof define.mock.calls[0]?.[1]).toBe("function");
    expect(registry.has(SANDBOX_WEBVIEW_TAG)).toBe(true);

    // Re-installing is idempotent and does not call define again.
    expect(install(host)).toBe(true);
    expect(define).toHaveBeenCalledTimes(1);
  });

  it("returns true without redefining when the tag is already registered", async () => {
    const existing = class ExistingElement {} as unknown as CustomElementConstructor;
    const define = vi.fn();
    const get = vi.fn((name: string) => (name === SANDBOX_WEBVIEW_TAG ? existing : null));
    vi.stubGlobal("HTMLElement", class FakeHTMLElement {});
    vi.stubGlobal("customElements", { define, get });
    vi.stubGlobal("document", {});
    vi.resetModules();

    const { installSandboxWebviewElement: install } = await import("./sandboxWebview.js");
    expect(install(host)).toBe(true);
    expect(define).not.toHaveBeenCalled();
  });

  it("returns false without throwing when customElements.define throws", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const define = vi.fn(() => {
      throw new SyntaxError(
        `Failed to execute 'define' on 'CustomElementRegistry': "${SANDBOX_WEBVIEW_TAG}" is not a valid custom element name`,
      );
    });
    const get = vi.fn(() => null);
    vi.stubGlobal("HTMLElement", class FakeHTMLElement {});
    vi.stubGlobal("customElements", { define, get });
    vi.stubGlobal("document", {});
    vi.resetModules();

    const { installSandboxWebviewElement: install } = await import("./sandboxWebview.js");
    let result: boolean | undefined;
    expect(() => {
      result = install(host);
    }).not.toThrow();
    expect(result).toBe(false);
    expect(define).toHaveBeenCalledTimes(1);
    expect(errorSpy).toHaveBeenCalled();
  });
});

describe("sandbox webview DOM creation points", () => {
  const readSource = (relativePath: string): string =>
    readFileSync(new URL(relativePath, import.meta.url), "utf8");

  it.each([
    "../src/browser-use/BrowserViewportSurface.tsx",
    "../src/rewards/RewardsWebview.tsx",
    "../src/settings/CodingPlanEmbeddedWebviewDialog.tsx",
  ])("%s renders <witcode-webview> instead of <webview>", (relativePath) => {
    const source = readSource(relativePath);
    expect(source).not.toMatch(/^\s*<webview(?=[\s/>])/m);
    expect(source).not.toMatch(/^\s*<\/webview>/m);
    expect(source).toMatch(/^\s*<witcode-webview(?=[\s/>])/m);
  });

  it("plugin-ui page plane creates the registered custom element", () => {
    const source = readSource("../src/plugin-ui/adapters/pluginUiPagePlane.ts");
    expect(source).not.toMatch(/createElement\(\s*["']webview["']\s*\)/);
    expect(source).toMatch(/createElement\(\s*["']witcode-webview["']\s*\)/);
  });

  it("declares JSX intrinsic types for the witcode-webview tag", () => {
    const source = readSource("../src/electron-webview.d.ts");
    expect(source).toContain('"witcode-webview":');
  });
});

// ---- Browser placeholder activation (human tabs) -----------------------------------------
//
// Human browser tabs render `<witcode-webview>` inside a plain Radix `TabsContent` with no
// `data-browser-use-tab-id` ancestor. Before the fix the element had no self `data-tab-id`, so
// `resolvePlaceholderTabId()` returned null, the placeholder stayed inert, and the native
// WebView2 guest was never attached (blank browser pane). These tests drive the registered
// custom element directly against a minimal DOM/customElements stub so no jsdom is required.

class FakeCustomElement extends EventTarget {
  static observedAttributes: string[] = [];
  isConnected = false;
  closestOwner: FakeCustomElement | null = null;
  rect = { left: 12, top: 24, width: 800, height: 600 };
  private readonly attributes = new Map<string, string>();

  getAttribute(name: string): string | null {
    return this.attributes.get(name) ?? null;
  }

  setAttribute(name: string, value: string): void {
    const oldValue = this.attributes.get(name) ?? null;
    this.attributes.set(name, String(value));
    this.notifyAttributeChange(name, oldValue, String(value));
  }

  removeAttribute(name: string): void {
    const oldValue = this.attributes.get(name) ?? null;
    this.attributes.delete(name);
    this.notifyAttributeChange(name, oldValue, null);
  }

  hasAttribute(name: string): boolean {
    return this.attributes.has(name);
  }

  closest(_selector: string): FakeCustomElement | null {
    return this.closestOwner;
  }

  getBoundingClientRect(): DOMRect {
    const { left, top, width, height } = this.rect;
    return {
      x: left,
      y: top,
      left,
      top,
      width,
      height,
      right: left + width,
      bottom: top + height,
      toJSON: () => ({}),
    } as DOMRect;
  }

  connect(): void {
    this.isConnected = true;
    (this as unknown as { connectedCallback?: () => void }).connectedCallback?.();
  }

  disconnect(): void {
    (this as unknown as { disconnectedCallback?: () => void }).disconnectedCallback?.();
    this.isConnected = false;
  }

  private notifyAttributeChange(
    name: string,
    oldValue: string | null,
    newValue: string | null,
  ): void {
    if (!this.isConnected) return;
    const observed = (this.constructor as { observedAttributes?: readonly string[] })
      .observedAttributes;
    if (!observed?.includes(name)) return;
    (
      this as unknown as {
        attributeChangedCallback?: (
          name: string,
          oldValue: string | null,
          newValue: string | null,
        ) => void;
      }
    ).attributeChangedCallback?.(name, oldValue, newValue);
  }
}

type PlaceholderElement = FakeCustomElement & {
  getWebContentsId?: () => number;
  getURL?: () => string;
  getTitle?: () => string;
  canGoBack?: () => boolean;
  canGoForward?: () => boolean;
  executeJavaScript?: (...args: unknown[]) => Promise<unknown>;
};

interface PlaceholderEventRecord {
  type: string;
  url?: string;
  isMainFrame?: boolean;
}

describe("browser placeholder custom element activation", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.resetModules();
  });

  async function createHarness(options: {
    attributes?: Record<string, string>;
    ownerTabId?: string;
    rect?: { left: number; top: number; width: number; height: number };
  } = {}) {
    const payloads: BrowserPlaceholderViewportPayload[] = [];
    const frames: Array<() => void> = [];
    const windowStub = {
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    };
    const registry = new Map<string, CustomElementConstructor>();
    vi.stubGlobal("HTMLElement", FakeCustomElement);
    vi.stubGlobal("customElements", {
      define: (name: string, constructor: CustomElementConstructor) => {
        registry.set(name, constructor);
      },
      get: (name: string) => registry.get(name) ?? null,
    });
    vi.stubGlobal("document", {});
    vi.stubGlobal("window", windowStub);
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
      frames.push(() => callback(0));
      return frames.length;
    });
    vi.stubGlobal("cancelAnimationFrame", vi.fn());
    vi.stubGlobal("getComputedStyle", () => ({
      display: "inline-flex",
      visibility: "visible",
    }));

    vi.resetModules();
    const api = await import("./sandboxWebview.js");
    const host = {
      resolveSandboxFrame: () => null,
      deliverSandboxPort: () => {},
      noteSandboxInteraction: () => {},
    };
    api.attachBrowserPlaceholderBridge(host, {
      updateViewport: (payload) => {
        payloads.push(payload);
      },
    });
    expect(api.installSandboxWebviewElement(host)).toBe(true);
    const Constructor = registry.get(SANDBOX_WEBVIEW_TAG);
    expect(typeof Constructor).toBe("function");

    const element = new Constructor!() as unknown as PlaceholderElement;
    element.rect = options.rect ?? { left: 12, top: 24, width: 800, height: 600 };
    if (options.ownerTabId) {
      const owner = new FakeCustomElement();
      owner.setAttribute("data-browser-use-tab-id", options.ownerTabId);
      element.closestOwner = owner;
    }
    for (const [name, value] of Object.entries(options.attributes ?? {})) {
      element.setAttribute(name, value);
    }

    const events: PlaceholderEventRecord[] = [];
    for (const type of [
      "did-attach",
      "dom-ready",
      "did-start-loading",
      "did-navigate",
      "did-stop-loading",
    ]) {
      element.addEventListener(type, (event) => {
        const navigation = event as Event & { url?: string; isMainFrame?: boolean };
        events.push({
          type,
          ...(navigation.url === undefined ? {} : { url: navigation.url }),
          ...(navigation.isMainFrame === undefined
            ? {}
            : { isMainFrame: navigation.isMainFrame }),
        });
      });
    }

    const flushFrames = () => {
      while (frames.length > 0) {
        frames.shift()?.();
      }
    };

    return { api, element, events, payloads, frames, flushFrames, windowStub };
  }

  it("activates for a human tab that only carries its own data-tab-id", async () => {
    const { api, element, events, payloads, flushFrames } = await createHarness({
      attributes: { src: "about:blank", "data-tab-id": "browser:04acdee3-human" },
    });

    element.connect();

    expect(typeof element.getWebContentsId).toBe("function");
    const webContentsId = element.getWebContentsId!();
    expect(webContentsId).toBe(api.syntheticWebContentsId("browser:04acdee3-human"));
    expect(element.getURL!()).toBe("about:blank");
    expect(element.getTitle!()).toBe("");
    expect(element.canGoBack!()).toBe(false);
    expect(element.canGoForward!()).toBe(false);

    const raw = element as unknown as Record<string, unknown>;
    // Unsupported native actions stay absent so capability probes remain truthful.
    expect(raw.reload).toBeUndefined();
    expect(raw.goBack).toBeUndefined();
    expect(raw.goForward).toBeUndefined();
    expect(raw.openDevTools).toBeUndefined();

    // Geometry is reported through the placeholder bridge with the element's own tab key.
    expect(payloads).toEqual([
      {
        tabId: "browser:04acdee3-human",
        rect: { x: 12, y: 24, width: 800, height: 600, visible: true },
      },
    ]);
    expect(events).toEqual([]);

    flushFrames();
    expect(events.map((event) => event.type)).toEqual(["did-attach", "dom-ready"]);

    api.notifyBrowserPlaceholderNavigated(webContentsId, "https://www.baidu.com/");
    expect(element.getURL!()).toBe("https://www.baidu.com/");
    expect(events.map((event) => event.type)).toEqual([
      "did-attach",
      "dom-ready",
      "did-start-loading",
      "did-navigate",
      "did-stop-loading",
    ]);
    expect(events.find((event) => event.type === "did-navigate")).toEqual({
      type: "did-navigate",
      url: "https://www.baidu.com/",
      isMainFrame: true,
    });
    await expect(element.executeJavaScript!()).rejects.toThrow(/placeholder/);
  });

  it("stays inert without its own data-tab-id or a browser-use ancestor (pre-fix human tab)", async () => {
    const { element, events, payloads, flushFrames } = await createHarness({
      attributes: { src: "about:blank" },
    });

    element.connect();
    flushFrames();

    const raw = element as unknown as Record<string, unknown>;
    expect(raw.getWebContentsId).toBeUndefined();
    expect(raw.getURL).toBeUndefined();
    expect(raw.executeJavaScript).toBeUndefined();
    expect(events).toEqual([]);
    expect(payloads).toEqual([]);
  });

  it("keeps activating browser-use tabs through the data-browser-use-tab-id ancestor", async () => {
    const { api, element, payloads, flushFrames } = await createHarness({
      attributes: { src: "about:blank" },
      ownerTabId: "agent-tab-7",
    });

    element.connect();
    flushFrames();

    expect(element.getWebContentsId?.()).toBe(api.syntheticWebContentsId("agent-tab-7"));
    expect(payloads.map((payload) => payload.tabId)).toEqual(["agent-tab-7"]);
  });

  it("prefers its own data-tab-id over a browser-use ancestor key", async () => {
    const { api, element, payloads, flushFrames } = await createHarness({
      attributes: { src: "about:blank", "data-tab-id": "browser:human-1" },
      ownerTabId: "agent-tab-7",
    });

    element.connect();
    flushFrames();

    expect(element.getWebContentsId?.()).toBe(api.syntheticWebContentsId("browser:human-1"));
    expect(payloads[0]?.tabId).toBe("browser:human-1");
  });

  it("activates when data-tab-id is assigned after the element is connected", async () => {
    const { api, element, payloads, flushFrames } = await createHarness({
      attributes: { src: "about:blank" },
    });

    element.connect();
    flushFrames();
    expect(element.getWebContentsId).toBeUndefined();

    element.setAttribute("data-tab-id", "browser:late-tab");

    expect(element.getWebContentsId?.()).toBe(api.syntheticWebContentsId("browser:late-tab"));
    expect(payloads.at(-1)).toEqual({
      tabId: "browser:late-tab",
      rect: { x: 12, y: 24, width: 800, height: 600, visible: true },
    });
  });

  it("rebuilds the placeholder when data-tab-id switches to another tab key", async () => {
    const { api, element, events, payloads, flushFrames } = await createHarness({
      attributes: { src: "about:blank", "data-tab-id": "browser:tab-a" },
    });

    element.connect();
    flushFrames();
    const previousWebContentsId = element.getWebContentsId!();
    expect(previousWebContentsId).toBe(api.syntheticWebContentsId("browser:tab-a"));

    element.setAttribute("data-tab-id", "browser:tab-b");

    expect(element.getWebContentsId?.()).toBe(api.syntheticWebContentsId("browser:tab-b"));
    expect(payloads.at(-1)?.tabId).toBe("browser:tab-b");

    const eventCount = events.length;
    api.notifyBrowserPlaceholderNavigated(previousWebContentsId, "https://stale.example/");
    expect(events).toHaveLength(eventCount);
  });
});
