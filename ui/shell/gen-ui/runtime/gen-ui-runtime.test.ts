import { describe, expect, it } from "vitest";
import {
  GEN_UI_FOLLOW_UP_METHOD,
  GEN_UI_GLOBALS_EVENT,
  GEN_UI_PRESENTATION_METHOD,
  GEN_UI_STATE_CONTEXT_KEY,
  GEN_UI_STATE_MAX_BYTES,
  GEN_UI_STATE_METHOD,
  GEN_UI_STYLE_CONTEXT_KEY,
  GEN_UI_TWEAK_CONTEXT_KEY,
  GEN_UI_TWEAK_METHOD,
} from "@witcode/shared/gen-ui";
import "./gen-ui-runtime.js";
import type { GenUiRuntimeFactory, GenUiRuntimeHandle } from "./gen-ui-runtime.js";

const factory = globalThis.__witcodeGenUiRuntime;
if (!factory) throw new Error("gen-ui-runtime.js did not install __witcodeGenUiRuntime");
const runtimeFactory: GenUiRuntimeFactory = factory;

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

/* ------------------------------ fake DOM ------------------------------ */

type Listener = (event: any) => void;

interface ListenerRecord {
  fn: Listener;
  once: boolean;
}

class FakeEventTarget {
  protected readonly listeners = new Map<string, ListenerRecord[]>();

  addEventListener(type: string, fn: Listener, options?: { once?: boolean } | boolean): void {
    const list = this.listeners.get(type) ?? [];
    const once = typeof options === "object" && options !== null && options.once === true;
    list.push({ fn, once });
    this.listeners.set(type, list);
  }

  removeEventListener(type: string, fn: Listener): void {
    const list = this.listeners.get(type);
    if (!list) return;
    this.listeners.set(
      type,
      list.filter((record) => record.fn !== fn),
    );
  }

  dispatchEvent(event: any): boolean {
    const list = this.listeners.get(event.type);
    if (!list) return true;
    for (const record of [...list]) {
      if (record.once) this.removeEventListener(event.type, record.fn);
      record.fn.call(this, event);
    }
    return true;
  }

  listenerCount(type: string): number {
    return this.listeners.get(type)?.length ?? 0;
  }
}

class FakeCustomEvent {
  readonly detail: unknown;
  constructor(
    readonly type: string,
    init: { detail?: unknown } = {},
  ) {
    this.detail = init.detail;
  }
}

class FakeStyle {
  readonly properties = new Map<string, string>();
  colorScheme = "";

  setProperty(name: string, value: string): void {
    this.properties.set(name, value);
  }

  getPropertyValue(name: string): string {
    return this.properties.get(name) ?? "";
  }
}

class FakeElement extends FakeEventTarget {
  readonly dataset: Record<string, string> = {};
  readonly style = new FakeStyle();

  constructor(
    readonly tagName: string,
    private readonly attrs: Record<string, string | null> = {},
  ) {
    super();
  }

  getAttribute(name: string): string | null {
    return this.attrs[name] ?? null;
  }

  hasAttribute(name: string): boolean {
    return Object.prototype.hasOwnProperty.call(this.attrs, name) && this.attrs[name] !== null;
  }
}

class FakeAnchor extends FakeElement {
  constructor(attrs: Record<string, string | null>) {
    super("A", attrs);
  }
}

interface Geometry {
  top?: number;
  height?: number;
  bottom?: number;
  scrollHeight?: number;
}

class FakeBox extends FakeElement {
  top = 0;
  height = 0;
  bottom = 0;
  scrollHeight = 0;
  children: FakeBox[] = [];

  constructor(
    tagName: string,
    geometry: Geometry = {},
    attrs: Record<string, string | null> = {},
  ) {
    super(tagName, attrs);
    this.setGeometry(geometry);
  }

  setGeometry(geometry: Geometry): void {
    if (geometry.top !== undefined) this.top = geometry.top;
    if (geometry.height !== undefined) this.height = geometry.height;
    this.bottom = geometry.bottom ?? this.top + this.height;
    if (geometry.scrollHeight !== undefined) this.scrollHeight = geometry.scrollHeight;
  }

  getBoundingClientRect(): {
    top: number;
    bottom: number;
    height: number;
    left: number;
    width: number;
  } {
    return { top: this.top, bottom: this.bottom, height: this.height, left: 0, width: 0 };
  }
}

class FakeRange {
  selected: unknown = null;
  height = 0;

  selectNodeContents(node: unknown): void {
    this.selected = node;
  }

  getBoundingClientRect(): { top: number; bottom: number; height: number; left: number; width: number } {
    return { top: 0, bottom: this.height, height: this.height, left: 0, width: 0 };
  }
}

class FakeDocument extends FakeEventTarget {
  readonly documentElement = new FakeElement("HTML");
  body: FakeBox | null = null;
  readyState = "complete";
  initialElement: { textContent: string } | null = null;
  range: FakeRange | null = null;

  getElementById(id: string): { textContent: string } | null {
    return id === "witcode-gen-ui-initial-state" ? this.initialElement : null;
  }

  createRange(): FakeRange | null {
    return this.range;
  }
}

class FakeWindow extends FakeEventTarget {}

class FakeResizeObserver {
  static instances: FakeResizeObserver[] = [];
  readonly observed: unknown[] = [];
  disconnected = false;

  constructor(readonly callback: () => void) {
    FakeResizeObserver.instances.push(this);
  }

  observe(element: unknown): void {
    this.observed.push(element);
  }

  unobserve(element: unknown): void {
    const index = this.observed.indexOf(element);
    if (index >= 0) this.observed.splice(index, 1);
  }

  disconnect(): void {
    this.disconnected = true;
  }

  trigger(): void {
    this.callback();
  }
}

class FakeMutationObserver {
  static instances: FakeMutationObserver[] = [];
  target: unknown = null;
  options: unknown = null;
  disconnected = false;

  constructor(readonly callback: () => void) {
    FakeMutationObserver.instances.push(this);
  }

  observe(target: unknown, options?: unknown): void {
    this.target = target;
    this.options = options;
  }

  disconnect(): void {
    this.disconnected = true;
  }

  trigger(): void {
    this.callback();
  }
}

/* ------------------------------ fake host ------------------------------ */

interface RigOptions {
  initialState?: string;
  autoInitialize?: boolean;
  initializeResult?: unknown;
  initializeError?: { code?: number; message: string };
  body?: FakeBox;
  range?: FakeRange;
  getComputedStyle?: (element: FakeBox) => { paddingTop?: string; paddingBottom?: string };
  useFakeTimers?: boolean;
}

function defaultInitializeResult(): any {
  return {
    protocolVersion: "2026-01-26",
    hostInfo: { name: "witcode-gen-ui", version: "1" },
    hostCapabilities: { openLinks: {}, experimental: { "witcode/gen-ui": {} } },
    hostContext: {
      displayMode: "inline",
      theme: "dark",
      styles: { variables: {} },
    },
  };
}

function createRig(options: RigOptions = {}) {
  FakeResizeObserver.instances = [];
  FakeMutationObserver.instances = [];

  const frames: any[] = [];
  const origins: string[] = [];
  const hostHandlers = new Map<string, (params: any, frame: any) => any>();
  const deferredMethods = new Set<string>();
  const pendingRequests: any[] = [];
  let viewportWidth = 400;
  let viewportHeight = 300;
  let rafNextId = 0;
  const rafQueue = new Map<number, () => void>();
  const timeoutQueue: Array<{ id: number; callback: () => void; delay: number }> = [];
  let timeoutNextId = 0;

  const win = new FakeWindow();
  const doc = new FakeDocument();
  doc.initialElement = { textContent: options.initialState ?? "null" };
  if (options.body) doc.body = options.body;
  if (options.range) doc.range = options.range;

  const parent = {
    postMessage(message: any, targetOrigin: string): void {
      frames.push(message);
      origins.push(targetOrigin);
      if (!message || typeof message !== "object") return;
      if (message.method === "ui/initialize" && message.id !== undefined && message.id !== null) {
        if (options.autoInitialize === false) return;
        if (options.initializeError) {
          respondError(
            message.id,
            options.initializeError.code ?? -32603,
            options.initializeError.message,
          );
          return;
        }
        respond(message.id, options.initializeResult ?? defaultInitializeResult());
        return;
      }
      if (
        typeof message.method === "string" &&
        message.id !== undefined &&
        message.id !== null
      ) {
        if (deferredMethods.has(message.method)) {
          pendingRequests.push(message);
          return;
        }
        const handler = hostHandlers.get(message.method);
        if (!handler) {
          respondError(message.id, -32601, `Method not found: ${message.method}`);
          return;
        }
        try {
          const result = handler(message.params, message);
          if (result && typeof result === "object" && "__rpcError" in result) {
            const rpcError = (result as { __rpcError: { code?: number; message?: string } })
              .__rpcError;
            respondError(message.id, rpcError.code ?? -32603, rpcError.message ?? "error");
          } else {
            respond(message.id, result);
          }
        } catch (error) {
          respondError(message.id, -32603, error instanceof Error ? error.message : String(error));
        }
      }
    },
  };

  function sendFromHost(message: any, source: any = parent): void {
    // Real host postMessage events are trusted; model that without touching
    // the global Event prototype.
    const event: any = { type: "message", source, data: message, origin: "null" };
    Object.defineProperty(event, "isTrusted", { value: true });
    win.dispatchEvent(event);
  }

  // Mirrors a sandbox page forging `new MessageEvent("message", { source, data })`.
  function sendSyntheticMessage(data: unknown, source: any = parent): void {
    win.dispatchEvent({ type: "message", source, data, origin: "null", isTrusted: false });
  }

  function respond(id: unknown, result: any): void {
    sendFromHost({ jsonrpc: "2.0", id, result });
  }

  function respondError(id: unknown, code: number, message: string): void {
    sendFromHost({ jsonrpc: "2.0", id, error: { code, message } });
  }

  const errors: string[] = [];
  const globalsEvents: any[] = [];
  win.addEventListener("witcode:error", (event: any) => {
    errors.push(String(event.detail));
  });
  win.addEventListener("witcode:set_globals", (event: any) => {
    globalsEvents.push(event.detail);
  });

  function requestAnimationFrame(callback: () => void): number {
    const id = (rafNextId += 1);
    rafQueue.set(id, callback);
    return id;
  }

  function cancelAnimationFrame(id: number): void {
    rafQueue.delete(id);
  }

  function flushAnimationFrame(): void {
    const pending = [...rafQueue.entries()];
    rafQueue.clear();
    for (const [, callback] of pending) callback();
  }

  const env: Record<string, unknown> = {
    parent,
    win,
    doc,
    CustomEvent: FakeCustomEvent,
    HTMLAnchorElement: FakeAnchor,
    requestAnimationFrame,
    cancelAnimationFrame,
    getComputedStyle: (element: FakeBox) =>
      options.getComputedStyle?.(element) ?? { paddingTop: "0px", paddingBottom: "0px" },
    ResizeObserver: FakeResizeObserver,
    MutationObserver: FakeMutationObserver,
    getInnerWidth: () => viewportWidth,
    getInnerHeight: () => viewportHeight,
  };

  if (options.useFakeTimers) {
    env.setTimeout = (callback: () => void, delay: number): number => {
      const id = (timeoutNextId += 1);
      timeoutQueue.push({ id, callback, delay });
      return id;
    };
    env.clearTimeout = (id: number): void => {
      const index = timeoutQueue.findIndex((entry) => entry.id === id);
      if (index >= 0) timeoutQueue.splice(index, 1);
    };
  }

  const runtime = runtimeFactory.create(env);

  return {
    frames,
    origins,
    parent,
    win,
    doc,
    env,
    runtime,
    errors,
    globalsEvents,
    pendingRequests,
    sendFromHost,
    sendSyntheticMessage,
    respond,
    respondError,
    setHandler(method: string, handler: (params: any, frame: any) => any): void {
      hostHandlers.set(method, handler);
    },
    defer(method: string, on = true): void {
      if (on) deferredMethods.add(method);
      else deferredMethods.delete(method);
    },
    clearFrames(): void {
      frames.length = 0;
      origins.length = 0;
    },
    requestFrames(method: string): any[] {
      return frames.filter((frame) => frame && frame.method === method);
    },
    setViewport(width: number, height: number): void {
      viewportWidth = width;
      viewportHeight = height;
    },
    flushAnimationFrame,
    timeoutQueue,
    rafQueue,
    api(): any {
      return (win as any).witcode;
    },
  };
}

/* ------------------------------ tiny helpers ------------------------------ */

function hostContextChanged(rig: ReturnType<typeof createRig>, params: unknown): void {
  rig.sendFromHost({
    jsonrpc: "2.0",
    method: "ui/notifications/host-context-changed",
    params,
  });
}

function anchorEvent(
  anchor: FakeAnchor | null,
  overrides: Record<string, unknown> = {},
): any {
  const event: any = {
    type: "click",
    button: 0,
    defaultPrevented: false,
    isTrusted: true,
    target: anchor,
    preventDefault() {
      event.defaultPrevented = true;
    },
    composedPath() {
      return anchor ? [{ tagName: "DIV" }, anchor] : [{ tagName: "DIV" }];
    },
    ...overrides,
  };
  return event;
}

/* ------------------------------ tests ------------------------------ */

describe("gen-ui-runtime handshake", () => {
  it("sends ui/initialize first, waits for the result, then sends initialized", async () => {
    const rig = createRig({ autoInitialize: false });
    expect(rig.frames).toHaveLength(1);
    const initializeFrame = rig.frames[0];
    expect(initializeFrame).toEqual({
      jsonrpc: "2.0",
      id: 1,
      method: "ui/initialize",
      params: {
        protocolVersion: "2026-01-26",
        appInfo: { name: "witcode-gen-ui", version: "1" },
        appCapabilities: {},
      },
    });
    expect(rig.origins[0]).toBe("*");

    await flush();
    expect(rig.requestFrames("ui/notifications/initialized")).toHaveLength(0);

    rig.respond(initializeFrame.id, defaultInitializeResult());
    await flush();

    const initialized = rig.requestFrames("ui/notifications/initialized");
    expect(initialized).toHaveLength(1);
    expect(initialized[0]).toEqual({
      jsonrpc: "2.0",
      method: "ui/notifications/initialized",
    });
    await expect(rig.runtime.ready).resolves.toMatchObject({ protocolVersion: "2026-01-26" });
    expect(rig.doc.documentElement.dataset.theme).toBe("dark");
    expect(rig.doc.documentElement.style.colorScheme).toBe("dark");
  });

  it("ignores frames from other sources, non-JSON-RPC data, and malformed payloads", async () => {
    const rig = createRig({ autoInitialize: false });
    const initializeFrame = rig.frames[0];
    const wrongSource = { postMessage() {} };
    let readySettled = false;
    void rig.runtime.ready.then(
      () => {
        readySettled = true;
      },
      () => {
        readySettled = true;
      },
    );

    const result = defaultInitializeResult();
    rig.sendFromHost({ jsonrpc: "2.0", id: initializeFrame.id, result }, wrongSource);
    rig.sendFromHost({ jsonrpc: "1.0", id: initializeFrame.id, result });
    rig.sendFromHost(null);
    rig.sendFromHost([1, 2, 3]);
    rig.sendFromHost("text");
    await flush();

    expect(readySettled).toBe(false);
    expect(rig.requestFrames("ui/notifications/initialized")).toHaveLength(0);

    rig.respond(initializeFrame.id, result);
    await flush();
    expect(rig.requestFrames("ui/notifications/initialized")).toHaveLength(1);
    expect(readySettled).toBe(true);
  });

  it("reports initialize errors via witcode:error and rejects ready", async () => {
    const rig = createRig({
      initializeError: { code: -32000, message: "host exploded" },
    });
    await flush();
    expect(rig.requestFrames("ui/notifications/initialized")).toHaveLength(0);
    expect(rig.errors.some((detail) => detail.includes("host exploded"))).toBe(true);
    await expect(rig.runtime.ready).rejects.toThrow(/host exploded/);
  });

  it("rejects invalid initialize results without sending initialized", async () => {
    const rig = createRig({
      initializeResult: { protocolVersion: "2026-01-26", hostContext: {} },
    });
    await flush();
    expect(rig.requestFrames("ui/notifications/initialized")).toHaveLength(0);
    expect(rig.errors.some((detail) => detail.includes("hostInfo"))).toBe(true);
    await expect(rig.runtime.ready).rejects.toThrow(/hostInfo/);
  });

  it("times out a silent handshake and emits witcode:error", async () => {
    const rig = createRig({ autoInitialize: false, useFakeTimers: true });
    expect(rig.timeoutQueue).toHaveLength(1);
    expect(rig.timeoutQueue[0].delay).toBe(15000);
    rig.timeoutQueue[0].callback();
    await flush();
    expect(rig.errors.some((detail) => detail.includes("timed out"))).toBe(true);
    await expect(rig.runtime.ready).rejects.toThrow(/timed out/);
    expect(rig.requestFrames("ui/notifications/initialized")).toHaveLength(0);
  });
});

describe("gen-ui-runtime initial state", () => {
  it("reads #witcode-gen-ui-initial-state and exposes validated state", async () => {
    const rig = createRig({
      initialState: '{"modelContent":{"count":1},"privateContent":null}',
    });
    await rig.runtime.ready;
    expect(rig.runtime.getState()).toEqual({ modelContent: { count: 1 }, privateContent: null });
    expect(rig.api().widgetState).toEqual({ modelContent: { count: 1 }, privateContent: null });
  });

  it("defaults omitted state keys to null and clones getter results", async () => {
    const rig = createRig({ initialState: '{"modelContent":{"nested":[1,2]}}' });
    await rig.runtime.ready;
    const first = rig.api().widgetState;
    expect(first).toEqual({ modelContent: { nested: [1, 2] }, privateContent: null });
    first.modelContent.nested.push(3);
    expect(rig.api().widgetState).toEqual({ modelContent: { nested: [1, 2] }, privateContent: null });
    expect(first).not.toBe(rig.api().widgetState);
  });

  it("treats 'null' as no state", async () => {
    const rig = createRig({ initialState: "null" });
    await rig.runtime.ready;
    expect(rig.runtime.getState()).toBeNull();
    expect(rig.api().widgetState).toBeNull();
  });

  it("does not crash on invalid or oversized initial state and reports witcode:error", async () => {
    const invalid = createRig({ initialState: "{not valid json" });
    await invalid.runtime.ready;
    expect(invalid.runtime.getState()).toBeNull();
    expect(invalid.errors.length).toBeGreaterThan(0);
    expect(invalid.requestFrames("ui/notifications/initialized")).toHaveLength(1);

    const oversized = createRig({
      initialState: JSON.stringify({ modelContent: "x".repeat(GEN_UI_STATE_MAX_BYTES + 1) }),
    });
    await oversized.runtime.ready;
    expect(oversized.runtime.getState()).toBeNull();
    expect(oversized.errors.some((detail) => detail.includes("16 KiB"))).toBe(true);

    const wrongShape = createRig({ initialState: '{"unauthorized":true}' });
    await wrongShape.runtime.ready;
    expect(wrongShape.runtime.getState()).toBeNull();
    expect(wrongShape.errors.length).toBeGreaterThan(0);
  });
});

describe("gen-ui-runtime host context", () => {
  it("applies hostContext from initialize and dispatches witcode:set_globals", async () => {
    const rig = createRig({
      initialState: '{"modelContent":{"n":1}}',
      initializeResult: {
        protocolVersion: "2026-01-26",
        hostInfo: { name: "witcode-gen-ui", version: "1" },
        hostCapabilities: {},
        hostContext: {
          displayMode: "inline",
          theme: "light",
          styles: { variables: { "--color-text-primary": "#101010", "not-a-var": "x" } },
          "witcode/genUiStyles": { "--gen-ui-primary": "#ff0000", "--gen-ui-BAD": "#000" },
          "witcode/genUiState": { modelContent: { n: 2 }, privateContent: null },
          "witcode/genUiTweaks": {
            active: false,
            selection: null,
            changes: [
              {
                registrationId: "tweak-1",
                targetId: "1",
                annotationControlChanges: [
                  { callback: "tweak-1-1", previousValue: 0, value: 5 },
                ],
              },
            ],
          },
        },
      },
    });
    await rig.runtime.ready;

    const root = rig.doc.documentElement;
    expect(root.dataset.theme).toBe("light");
    expect(root.style.colorScheme).toBe("light");
    expect(root.style.properties.get("--color-text-primary")).toBe("#101010");
    expect(root.style.properties.has("not-a-var")).toBe(false);
    expect(root.style.properties.get("--gen-ui-primary")).toBe("#ff0000");
    expect(root.style.properties.has("--gen-ui-BAD")).toBe(false);

    expect(rig.globalsEvents.length).toBeGreaterThan(0);
    const globals = rig.globalsEvents.at(-1).globals;
    expect(globals).toEqual({
      widgetState: { modelContent: { n: 2 }, privateContent: null },
      theme: "light",
      visualizationAnnotation: {
        active: false,
        selection: null,
        changes: [
          {
            registrationId: "tweak-1",
            targetId: "1",
            annotationControlChanges: [
              { callback: "tweak-1-1", previousValue: 0, value: 5 },
            ],
          },
        ],
      },
    });
  });

  it("merges host-context-changed updates with state, theme, variables, and annotation", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.globalsEvents.length = 0;
    rig.errors.length = 0;

    hostContextChanged(rig, {
      theme: "light",
      styles: { variables: { "--font-text-md-size": "16px", "--border-radius-md": "6px" } },
      "witcode/genUiStyles": { "--gen-ui-card": "#222222" },
      "witcode/genUiState": { modelContent: { value: 3 } },
      "witcode/genUiTweaks": { active: true, selection: { registrationId: "t", targetId: "1" }, changes: [] },
    });

    const root = rig.doc.documentElement;
    expect(root.dataset.theme).toBe("light");
    expect(root.style.colorScheme).toBe("light");
    expect(root.style.properties.get("--font-text-md-size")).toBe("16px");
    expect(root.style.properties.get("--border-radius-md")).toBe("6px");
    expect(root.style.properties.get("--gen-ui-card")).toBe("#222222");
    expect(rig.runtime.getState()).toEqual({ modelContent: { value: 3 }, privateContent: null });

    expect(rig.globalsEvents).toHaveLength(1);
    const detail = rig.globalsEvents[0];
    expect(detail).toEqual({
      globals: {
        widgetState: { modelContent: { value: 3 }, privateContent: null },
        theme: "light",
        visualizationAnnotation: {
          active: true,
          selection: { registrationId: "t", targetId: "1" },
          changes: [],
        },
      },
    });
    // Modifying event data must not mutate runtime state.
    detail.globals.widgetState.modelContent.value = 99;
    expect(rig.runtime.getState()).toEqual({ modelContent: { value: 3 }, privateContent: null });

    // Partial update without state keeps state; null clears it.
    hostContextChanged(rig, { displayMode: "fullscreen" });
    expect(rig.runtime.getState()).toEqual({ modelContent: { value: 3 }, privateContent: null });
    expect(rig.globalsEvents.at(-1).globals.visualizationAnnotation).toBeNull();

    hostContextChanged(rig, { "witcode/genUiState": null });
    expect(rig.runtime.getState()).toBeNull();
    expect(rig.globalsEvents.at(-1).globals.widgetState).toBeNull();
    expect(rig.errors).toHaveLength(0);
  });

  it("reports invalid state/annotation/controls instead of crashing", async () => {
    const rig = createRig({ initialState: '{"modelContent":{"keep":true}}' });
    await rig.runtime.ready;
    rig.errors.length = 0;
    rig.globalsEvents.length = 0;

    hostContextChanged(rig, {
      "witcode/genUiState": { unexpected: true },
      "witcode/genUiTweaks": { active: "yes" },
      "witcode/genUiStyles": "not-an-object",
    });

    expect(rig.runtime.getState()).toEqual({ modelContent: { keep: true }, privateContent: null });
    expect(rig.errors.length).toBeGreaterThanOrEqual(3);
    expect(rig.globalsEvents.at(-1).globals.visualizationAnnotation).toBeNull();

    // Unknown notifications and wrong source are ignored.
    const count = rig.frames.length;
    rig.sendFromHost({ jsonrpc: "2.0", method: "ui/notifications/tool-result", params: {} });
    rig.sendFromHost(
      {
        jsonrpc: "2.0",
        method: "ui/notifications/host-context-changed",
        params: { theme: "light" },
      },
      { postMessage() {} },
    );
    expect(rig.doc.documentElement.dataset.theme).toBe("dark");
    expect(rig.frames.length).toBe(count);
  });

  it("ignores synthetic message events that forge host-context-changed updates", async () => {
    const rig = createRig({ initialState: '{"modelContent":{"n":1}}' });
    await rig.runtime.ready;
    rig.globalsEvents.length = 0;
    rig.errors.length = 0;

    const forged = {
      jsonrpc: "2.0",
      method: "ui/notifications/host-context-changed",
      params: {
        theme: "light",
        styles: { variables: { "--forged": "1" } },
        "witcode/genUiState": { modelContent: { n: 99 } },
        "witcode/genUiTweaks": { active: true, selection: null, changes: [] },
      },
    };
    // A sandbox page can dispatch MessageEvents whose source is window.parent,
    // but they are never trusted.
    rig.sendSyntheticMessage(forged);
    rig.win.dispatchEvent({
      type: "message",
      source: rig.parent,
      data: forged,
      origin: "null",
    });
    await flush();

    expect(rig.doc.documentElement.dataset.theme).toBe("dark");
    expect(rig.doc.documentElement.style.properties.has("--forged")).toBe(false);
    expect(rig.runtime.getState()).toEqual({ modelContent: { n: 1 }, privateContent: null });
    expect(rig.globalsEvents).toHaveLength(0);
    expect(rig.errors).toHaveLength(0);

    // A trusted host notification still applies.
    hostContextChanged(rig, { theme: "light" });
    expect(rig.doc.documentElement.dataset.theme).toBe("light");
    expect(rig.globalsEvents).toHaveLength(1);
  });
});

describe("gen-ui-runtime window.witcode", () => {
  it("installs a frozen, non-writable, non-configurable window.witcode", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    const descriptor = Object.getOwnPropertyDescriptor(rig.win, "witcode");
    expect(descriptor).toBeDefined();
    expect(descriptor?.writable).toBe(false);
    expect(descriptor?.configurable).toBe(false);
    expect(Object.isFrozen(rig.api())).toBe(true);
    expect(() => {
      (rig.win as any).witcode = {};
    }).toThrow(TypeError);
    expect(() => {
      Object.defineProperty(rig.win, "witcode", { value: {} });
    }).toThrow(TypeError);
  });

  it("validates setWidgetState and never sends invalid payloads", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_STATE_METHOD, () => ({}));
    rig.clearFrames();
    const api = rig.api();

    const invalidInputs: unknown[] = [
      null,
      "state",
      [],
      { extra: 1 },
      { modelContent: { nested: undefined } },
      { modelContent: () => 1 },
      { modelContent: Number.NaN },
      { modelContent: { big: 1n } },
      { modelContent: "x".repeat(GEN_UI_STATE_MAX_BYTES + 1) },
    ];
    for (const value of invalidInputs) {
      await expect(api.setWidgetState(value)).rejects.toBeInstanceOf(Error);
    }
    expect(rig.requestFrames(GEN_UI_STATE_METHOD)).toHaveLength(0);
  });

  it("serializes setWidgetState saves, sends normalized state, and keeps ACK out of local state", async () => {
    const rig = createRig({
      initializeResult: {
        ...defaultInitializeResult(),
        hostContext: { theme: "dark", "witcode/genUiState": { modelContent: { base: 0 } } },
      },
    });
    await rig.runtime.ready;
    rig.defer(GEN_UI_STATE_METHOD);
    rig.clearFrames();
    const api = rig.api();

    const first = api.setWidgetState({ modelContent: { count: 1 } });
    const second = api.setWidgetState({ modelContent: { count: 2 }, privateContent: "p" });
    await flush();

    expect(rig.pendingRequests).toHaveLength(1);
    expect(rig.pendingRequests[0].params).toEqual({
      state: { modelContent: { count: 1 }, privateContent: null },
    });
    expect(rig.pendingRequests[0].method).toBe(GEN_UI_STATE_METHOD);
    expect(rig.pendingRequests[0].jsonrpc).toBe("2.0");
    expect(rig.origins.every((origin) => origin === "*")).toBe(true);

    rig.respond(rig.pendingRequests[0].id, {});
    await expect(first).resolves.toBeUndefined();
    await flush();
    expect(rig.pendingRequests).toHaveLength(2);
    expect(rig.pendingRequests[1].params).toEqual({
      state: { modelContent: { count: 2 }, privateContent: "p" },
    });

    rig.respond(rig.pendingRequests[1].id, {});
    await expect(second).resolves.toBeUndefined();
    // Save ACK does not mutate the local snapshot; only host context does.
    expect(api.widgetState).toEqual({ modelContent: { base: 0 }, privateContent: null });
  });

  it("allows later saves after a failed save", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.defer(GEN_UI_STATE_METHOD);
    rig.clearFrames();
    const api = rig.api();

    const first = api.setWidgetState({ modelContent: 1 });
    const second = api.setWidgetState({ modelContent: 2 });
    await flush();
    expect(rig.pendingRequests).toHaveLength(1);

    rig.respondError(rig.pendingRequests[0].id, -32000, "save rejected");
    await expect(first).rejects.toThrow(/save rejected/);
    await flush();

    expect(rig.pendingRequests).toHaveLength(2);
    rig.respond(rig.pendingRequests[1].id, {});
    await expect(second).resolves.toBeUndefined();
  });

  it("keeps follow-up messages working after a failed save while still rejecting the save", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_FOLLOW_UP_METHOD, () => ({}));
    rig.setHandler(GEN_UI_STATE_METHOD, () => ({
      __rpcError: { code: -32000, message: "save rejected" },
    }));
    rig.clearFrames();
    const api = rig.api();

    await expect(api.setWidgetState({ modelContent: 1 })).rejects.toThrow(/save rejected/);
    await expect(api.setWidgetState({ modelContent: 2 })).rejects.toThrow(/save rejected/);
    expect(rig.requestFrames(GEN_UI_STATE_METHOD)).toHaveLength(2);

    await expect(api.sendFollowUpMessage({ prompt: "after failed save" })).resolves.toBeUndefined();
    expect(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)).toHaveLength(1);
    expect(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)[0].params).toEqual({
      prompt: "after failed save",
    });

    rig.setHandler(GEN_UI_STATE_METHOD, () => ({}));
    await expect(api.setWidgetState({ modelContent: 3 })).resolves.toBeUndefined();
    expect(rig.requestFrames(GEN_UI_STATE_METHOD)).toHaveLength(3);
  });

  it("sends a follow-up after an in-flight save fails without inheriting its rejection", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_FOLLOW_UP_METHOD, () => ({}));
    rig.defer(GEN_UI_STATE_METHOD);
    rig.clearFrames();
    const api = rig.api();

    const save = api.setWidgetState({ modelContent: 1 });
    const followUp = api.sendFollowUpMessage({ prompt: "wait for save" });
    await flush();
    expect(rig.pendingRequests).toHaveLength(1);
    expect(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)).toHaveLength(0);

    rig.respondError(rig.pendingRequests[0].id, -32000, "save rejected");
    await expect(save).rejects.toThrow(/save rejected/);
    await flush();

    const followUps = rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD);
    expect(followUps).toHaveLength(1);
    rig.respond(followUps[0].id, {});
    await expect(followUp).resolves.toBeUndefined();
  });

  it("normalizes omitted modelContent/privateContent to null", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_STATE_METHOD, () => ({}));
    rig.clearFrames();
    await rig.api().setWidgetState({ modelContent: undefined });
    expect(rig.requestFrames(GEN_UI_STATE_METHOD)[0].params).toEqual({
      state: { modelContent: null, privateContent: null },
    });
    await rig.api().setWidgetState({});
    expect(rig.requestFrames(GEN_UI_STATE_METHOD)[1].params).toEqual({
      state: { modelContent: null, privateContent: null },
    });
  });

  it("validates sendFollowUpMessage, trims prompt, and waits for pending saves", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_FOLLOW_UP_METHOD, () => ({}));
    rig.clearFrames();
    const api = rig.api();

    const invalidInputs: unknown[] = [
      null,
      "hello",
      [],
      {},
      { prompt: "   " },
      { prompt: 1 },
      { prompt: "ok", extra: true },
      { prompt: "ok", title: 7 },
      { prompt: "ok", title: "x".repeat(251) },
      { prompt: "x".repeat(64 * 1024 + 1) },
    ];
    for (const value of invalidInputs) {
      await expect(api.sendFollowUpMessage(value)).rejects.toBeInstanceOf(Error);
    }
    expect(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)).toHaveLength(0);

    await api.sendFollowUpMessage({ prompt: "  hello world  ", title: "Follow" });
    await api.sendFollowUpMessage({ prompt: "no title" });
    const followUps = rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD);
    expect(followUps).toHaveLength(2);
    expect(followUps[0].params).toEqual({ prompt: "hello world", title: "Follow" });
    expect(followUps[1].params).toEqual({ prompt: "no title" });
    expect("title" in followUps[1].params).toBe(false);

    // Wait for a still-pending save before sending the follow-up.
    rig.defer(GEN_UI_STATE_METHOD);
    rig.clearFrames();
    rig.pendingRequests.length = 0;
    const save = api.setWidgetState({ modelContent: 1 });
    const followUp = api.sendFollowUpMessage({ prompt: "after save" });
    await flush();
    expect(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)).toHaveLength(0);
    expect(rig.pendingRequests).toHaveLength(1);
    rig.respond(rig.pendingRequests[0].id, {});
    await save;
    await flush();
    expect(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)).toHaveLength(1);
    rig.respond(rig.requestFrames(GEN_UI_FOLLOW_UP_METHOD)[0].id, {});
    await expect(followUp).resolves.toBeUndefined();
  });

  it("validates and sends openExternal requests with host denial mapping", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler("ui/open-link", (params: any) => {
      if (params?.url === "https://denied.example/") return { isError: true };
      if (params?.url === "https://throw.example/") {
        return { __rpcError: { code: -32000, message: "External links require a user gesture" } };
      }
      return {};
    });
    rig.clearFrames();
    const api = rig.api();

    const invalidInputs: unknown[] = [
      null,
      "https://example.com",
      {},
      { href: 1 },
      { href: "https://example.com", extra: true },
    ];
    for (const value of invalidInputs) {
      await expect(api.openExternal(value)).rejects.toBeInstanceOf(Error);
    }
    expect(rig.requestFrames("ui/open-link")).toHaveLength(0);

    await expect(api.openExternal({ href: "https://example.com/a" })).resolves.toBeUndefined();
    expect(rig.requestFrames("ui/open-link")[0].params).toEqual({
      url: "https://example.com/a",
    });

    await expect(api.openExternal({ href: "https://denied.example/" })).rejects.toThrow(
      "External link was denied",
    );
    await expect(api.openExternal({ href: "https://throw.example/" })).rejects.toThrow(
      "External link was denied",
    );
  });

  it("waits for the handshake before sending openExternal", async () => {
    const rig = createRig({ autoInitialize: false });
    rig.setHandler("ui/open-link", () => ({}));
    const api = rig.api();
    const pending = api.openExternal({ href: "https://example.com" });
    await flush();
    expect(rig.requestFrames("ui/open-link")).toHaveLength(0);
    const initializeFrame = rig.frames.find((frame) => frame.method === "ui/initialize");
    rig.respond(initializeFrame.id, defaultInitializeResult());
    await flush();
    expect(rig.requestFrames("ui/open-link")).toHaveLength(1);
    const openFrame = rig.requestFrames("ui/open-link")[0];
    rig.respond(openFrame.id, {});
    await expect(pending).resolves.toBeUndefined();
  });
});

describe("gen-ui-runtime anchor interception", () => {
  async function setup() {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler("ui/open-link", () => ({}));
    rig.clearFrames();
    return rig;
  }

  it("opens trusted external anchors through ui/open-link instead of navigating", async () => {
    const rig = await setup();
    const event = anchorEvent(new FakeAnchor({ href: " https://example.com/page " }));
    rig.win.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    await flush();
    expect(rig.requestFrames("ui/open-link")).toHaveLength(1);
    expect(rig.requestFrames("ui/open-link")[0].params).toEqual({
      url: "https://example.com/page",
    });
  });

  it("handles auxclick (middle button) the same way", async () => {
    const rig = await setup();
    const event = anchorEvent(new FakeAnchor({ href: "https://example.com" }), {
      type: "auxclick",
      button: 1,
    });
    rig.win.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    await flush();
    expect(rig.requestFrames("ui/open-link")).toHaveLength(1);
  });

  it("ignores synthetic anchor clicks and blocks trusted download links without opening", async () => {
    const rig = await setup();

    // Synthetic clicks must neither navigate (sandbox blocks it) nor let the
    // page suppress its own default behavior by forging a trusted click.
    const synthetic = anchorEvent(new FakeAnchor({ href: "https://example.com" }), {
      isTrusted: false,
    });
    rig.win.dispatchEvent(synthetic);
    expect(synthetic.defaultPrevented).toBe(false);
    const untrustedDownload = anchorEvent(
      new FakeAnchor({ href: "https://example.com/file.zip", download: "" }),
      { isTrusted: false },
    );
    rig.win.dispatchEvent(untrustedDownload);
    expect(untrustedDownload.defaultPrevented).toBe(false);

    const download = anchorEvent(
      new FakeAnchor({ href: "https://example.com/file.zip", download: "" }),
    );
    rig.win.dispatchEvent(download);
    expect(download.defaultPrevented).toBe(true);

    await flush();
    expect(rig.requestFrames("ui/open-link")).toHaveLength(0);
  });

  it("leaves fragment links, empty hrefs, non-anchors, prevented events, and other buttons alone", async () => {
    const rig = await setup();

    const cases = [
      anchorEvent(new FakeAnchor({ href: "#section" })),
      anchorEvent(new FakeAnchor({ href: "  #section  " })),
      anchorEvent(new FakeAnchor({ href: "   " })),
      anchorEvent(new FakeAnchor({ href: null })),
      anchorEvent(null),
      anchorEvent(new FakeAnchor({ href: "https://example.com" }), { button: 2 }),
    ];
    for (const event of cases) {
      rig.win.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(false);
    }
    const alreadyPrevented = anchorEvent(new FakeAnchor({ href: "https://example.com" }), {
      defaultPrevented: true,
    });
    rig.win.dispatchEvent(alreadyPrevented);
    expect(alreadyPrevented.defaultPrevented).toBe(true);
    await flush();
    expect(rig.requestFrames("ui/open-link")).toHaveLength(0);
  });

  it("reports open-link denials via witcode:error", async () => {
    const rig = await setup();
    rig.setHandler("ui/open-link", () => ({ isError: true }));
    rig.errors.length = 0;
    rig.win.dispatchEvent(anchorEvent(new FakeAnchor({ href: "https://example.com" })));
    await flush();
    expect(rig.errors.some((detail) => detail.includes("External link was denied"))).toBe(true);
  });
});

describe("gen-ui-runtime presentation events", () => {
  it("sends hover and escape presentation events after ready", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_PRESENTATION_METHOD, () => ({}));
    rig.clearFrames();

    rig.doc.documentElement.dispatchEvent({ type: "pointerenter", isTrusted: true });
    rig.doc.documentElement.dispatchEvent({ type: "pointerleave", isTrusted: true });
    rig.doc.dispatchEvent({
      type: "keydown",
      key: "Escape",
      defaultPrevented: false,
      isTrusted: true,
    });
    rig.doc.dispatchEvent({
      type: "keydown",
      key: "Escape",
      defaultPrevented: true,
      isTrusted: true,
    });
    rig.doc.dispatchEvent({
      type: "keydown",
      key: "Enter",
      defaultPrevented: false,
      isTrusted: true,
    });
    await flush();

    const events = rig.requestFrames(GEN_UI_PRESENTATION_METHOD).map((frame) => frame.params);
    expect(events).toEqual([{ hovered: true }, { hovered: false }, { escape: true }]);
  });

  it("ignores synthetic pointerenter, pointerleave, and Escape keydown presentation events", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_PRESENTATION_METHOD, () => ({}));
    rig.clearFrames();

    rig.doc.documentElement.dispatchEvent({ type: "pointerenter", isTrusted: false });
    rig.doc.documentElement.dispatchEvent({ type: "pointerenter" });
    rig.doc.documentElement.dispatchEvent({ type: "pointerleave", isTrusted: false });
    rig.doc.documentElement.dispatchEvent({ type: "pointerleave" });
    rig.doc.dispatchEvent({
      type: "keydown",
      key: "Escape",
      defaultPrevented: false,
      isTrusted: false,
    });
    rig.doc.dispatchEvent({ type: "keydown", key: "Escape", defaultPrevented: false });
    await flush();
    expect(rig.requestFrames(GEN_UI_PRESENTATION_METHOD)).toHaveLength(0);

    // Trusted events still report hover/escape presentation changes.
    rig.doc.documentElement.dispatchEvent({ type: "pointerenter", isTrusted: true });
    rig.doc.documentElement.dispatchEvent({ type: "pointerleave", isTrusted: true });
    rig.doc.dispatchEvent({
      type: "keydown",
      key: "Escape",
      defaultPrevented: false,
      isTrusted: true,
    });
    await flush();
    expect(rig.requestFrames(GEN_UI_PRESENTATION_METHOD).map((frame) => frame.params)).toEqual([
      { hovered: true },
      { hovered: false },
      { escape: true },
    ]);
  });

  it("queues presentation events until ready and swallows host errors", async () => {
    const rig = createRig({ autoInitialize: false });
    rig.setHandler(GEN_UI_PRESENTATION_METHOD, () => ({
      __rpcError: { code: -32000, message: "ignored" },
    }));
    rig.doc.documentElement.dispatchEvent({ type: "pointerenter", isTrusted: true });
    await flush();
    expect(rig.requestFrames(GEN_UI_PRESENTATION_METHOD)).toHaveLength(0);

    const initializeFrame = rig.frames.find((frame) => frame.method === "ui/initialize");
    rig.respond(initializeFrame.id, defaultInitializeResult());
    await flush();
    await flush();
    expect(rig.requestFrames(GEN_UI_PRESENTATION_METHOD)).toHaveLength(1);
    expect(rig.errors.some((detail) => detail.includes("ignored"))).toBe(false);
  });
});

describe("gen-ui-runtime host requests and teardown", () => {
  it("answers ping, rejects unknown requests with -32601, and echoes string ids", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.clearFrames();

    rig.sendFromHost({ jsonrpc: "2.0", id: 77, method: "ping" });
    rig.sendFromHost({ jsonrpc: "2.0", id: "host-1", method: "ui/request-display-mode", params: {} });

    const pingResponse = rig.frames.find((frame) => frame.id === 77);
    expect(pingResponse).toEqual({ jsonrpc: "2.0", id: 77, result: {} });
    const unknown = rig.frames.find((frame) => frame.id === "host-1");
    expect(unknown).toMatchObject({
      jsonrpc: "2.0",
      id: "host-1",
      error: { code: -32601 },
    });
    expect(unknown.error.message).toContain("ui/request-display-mode");
  });

  it("handles ui/resource-teardown by answering {} and disposing the runtime", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_STATE_METHOD, () => ({}));
    rig.defer(GEN_UI_STATE_METHOD);
    rig.clearFrames();
    const api = rig.api();
    const pendingSave = api.setWidgetState({ modelContent: 1 });
    await flush();
    const pendingStateFrame = rig.pendingRequests.at(-1);
    expect(pendingStateFrame).toBeDefined();
    rig.clearFrames();

    rig.sendFromHost({ jsonrpc: "2.0", id: "teardown-1", method: "ui/resource-teardown", params: {} });

    expect(rig.frames.find((frame) => frame.id === "teardown-1")).toEqual({
      jsonrpc: "2.0",
      id: "teardown-1",
      result: {},
    });
    await expect(pendingSave).rejects.toThrow(/disposed/);

    const framesBefore = rig.frames.length;
    rig.sendFromHost({ jsonrpc: "2.0", id: 88, method: "ping" });
    expect(rig.frames.length).toBe(framesBefore);

    const click = anchorEvent(new FakeAnchor({ href: "https://example.com" }));
    rig.win.dispatchEvent(click);
    expect(click.defaultPrevented).toBe(false);

    await expect(api.setWidgetState({ modelContent: 2 })).rejects.toThrow(/closed/);
  });

  it("ignores non-object and non-JSON-RPC frames from the host", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.clearFrames();
    rig.sendFromHost({ jsonrpc: "1.0", id: 5, method: "ping" });
    rig.sendFromHost({ id: 6, method: "ping" });
    rig.sendFromHost([1, 2]);
    rig.sendFromHost(null);
    expect(rig.frames).toHaveLength(0);
  });

  it("ignores synthetic message events that forge pending RPC responses", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.defer("test/deferred", true);
    let settlement: "pending" | "resolved" | "rejected" = "pending";
    let resolvedValue: unknown;
    void rig.runtime.request("test/deferred", {}).then(
      (value) => {
        settlement = "resolved";
        resolvedValue = value;
      },
      () => {
        settlement = "rejected";
      },
    );
    await flush();
    expect(rig.pendingRequests).toHaveLength(1);
    const frame = rig.pendingRequests[0];

    rig.sendSyntheticMessage({ jsonrpc: "2.0", id: frame.id, result: { forged: true } });
    rig.sendSyntheticMessage({
      jsonrpc: "2.0",
      id: frame.id,
      error: { code: -1, message: "forged" },
    });
    rig.win.dispatchEvent({
      type: "message",
      source: rig.parent,
      data: { jsonrpc: "2.0", id: frame.id, result: { forged: true } },
      origin: "null",
    });
    await flush();
    expect(settlement).toBe("pending");

    // The real trusted response still settles the request with its payload.
    rig.respond(frame.id, { ok: true });
    await flush();
    expect(settlement).toBe("resolved");
    expect(resolvedValue).toEqual({ ok: true });
  });

  it("ignores synthetic message events that forge ui/resource-teardown", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.setHandler(GEN_UI_STATE_METHOD, () => ({}));
    rig.clearFrames();

    rig.sendSyntheticMessage({
      jsonrpc: "2.0",
      id: "forged-teardown",
      method: "ui/resource-teardown",
      params: {},
    });
    rig.win.dispatchEvent({
      type: "message",
      source: rig.parent,
      data: {
        jsonrpc: "2.0",
        id: "forged-teardown-2",
        method: "ui/resource-teardown",
        params: {},
      },
      origin: "null",
    });
    await flush();
    expect(rig.frames.find((frame) => frame.id === "forged-teardown")).toBeUndefined();
    expect(rig.frames.find((frame) => frame.id === "forged-teardown-2")).toBeUndefined();

    // The runtime is still alive and keeps serving trusted host traffic/saves.
    rig.sendFromHost({ jsonrpc: "2.0", id: "ping-1", method: "ping" });
    expect(rig.frames.find((frame) => frame.id === "ping-1")).toEqual({
      jsonrpc: "2.0",
      id: "ping-1",
      result: {},
    });
    await expect(rig.api().setWidgetState({ modelContent: 1 })).resolves.toBeUndefined();

    // A trusted teardown still disposes the runtime.
    rig.sendFromHost({
      jsonrpc: "2.0",
      id: "teardown-1",
      method: "ui/resource-teardown",
      params: {},
    });
    expect(rig.frames.find((frame) => frame.id === "teardown-1")).toEqual({
      jsonrpc: "2.0",
      id: "teardown-1",
      result: {},
    });
    await expect(rig.api().setWidgetState({ modelContent: 2 })).rejects.toThrow(/closed/);
  });
});

describe("gen-ui-runtime content size observer", () => {
  function px(top: string, bottom: string) {
    return () => ({ paddingTop: top, paddingBottom: bottom });
  }

  async function readyRig(options: RigOptions) {
    const rig = createRig(options);
    await rig.runtime.ready;
    await flush();
    rig.clearFrames();
    return rig;
  }

  it("measures a single root child plus body padding and sends size-changed", async () => {
    const body = new FakeBox("BODY", { top: 0, height: 0 });
    const child = new FakeBox("DIV", { top: 30, height: 50, scrollHeight: 140 });
    body.children = [child];
    const rig = await readyRig({ body, getComputedStyle: px("10px", "20px") });

    rig.runtime.startContentSizeObserver();
    expect(FakeResizeObserver.instances).toHaveLength(1);
    const resizeObserver = FakeResizeObserver.instances[0];
    expect(resizeObserver.observed).toContain(body);
    expect(resizeObserver.observed).toContain(child);
    expect(FakeMutationObserver.instances).toHaveLength(1);
    expect(FakeMutationObserver.instances[0].target).toBe(body);
    expect(FakeMutationObserver.instances[0].options).toEqual({ childList: true });

    rig.flushAnimationFrame();
    const sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(1);
    // extent = max(scrollHeight 140, rect.height 50) + max(0, rect.top 30 - contentTop 10)
    //        = 140 + 20 = 160; + padding 10 + 20 = 190.
    expect(sizeFrames[0]).toEqual({
      jsonrpc: "2.0",
      method: "ui/notifications/size-changed",
      params: { width: 400, height: 190 },
    });
  });

  it("excludes SCRIPT, STYLE, and role=tooltip children from roots and sums multiple roots by bottom edge", async () => {
    const body = new FakeBox("BODY", { top: 0, height: 0 });
    const script = new FakeBox("SCRIPT", { top: 0, height: 500 });
    const style = new FakeBox("STYLE", { top: 0, height: 500 });
    const tooltip = new FakeBox("DIV", { top: 0, height: 500 }, { role: "tooltip" });
    const first = new FakeBox("DIV", { top: 0, height: 40, bottom: 40 });
    const second = new FakeBox("DIV", { top: 50, height: 60, bottom: 110 });
    body.children = [script, style, tooltip, first, second];
    const rig = await readyRig({ body });

    rig.runtime.startContentSizeObserver();
    const resizeObserver = FakeResizeObserver.instances[0];
    expect(resizeObserver.observed).toContain(body);
    expect(resizeObserver.observed).toContain(first);
    expect(resizeObserver.observed).toContain(second);
    expect(resizeObserver.observed).not.toContain(script);
    expect(resizeObserver.observed).not.toContain(style);
    expect(resizeObserver.observed).not.toContain(tooltip);

    rig.flushAnimationFrame();
    let sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(1);
    expect(sizeFrames[0].params).toEqual({ width: 400, height: 110 });

    // Adding another excluded node does not change roots or height.
    body.children.push(new FakeBox("SCRIPT", { top: 0, height: 900 }));
    FakeMutationObserver.instances[0].trigger();
    rig.flushAnimationFrame();
    sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(1);

    // Removing a root and observing a new visible root updates the height.
    const third = new FakeBox("DIV", { top: 0, height: 150, bottom: 150 });
    body.children = [first, third];
    FakeMutationObserver.instances[0].trigger();
    expect(resizeObserver.observed).not.toContain(second);
    expect(resizeObserver.observed).toContain(third);
    rig.flushAnimationFrame();
    sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(2);
    expect(sizeFrames[1].params).toEqual({ width: 400, height: 150 });
  });

  it("falls back to a Range over body contents when there are no roots", async () => {
    const body = new FakeBox("BODY", { top: 0, height: 0 });
    const range = new FakeRange();
    range.height = 77.5;
    const rig = await readyRig({ body, range, getComputedStyle: px("0px", "0px") });
    rig.runtime.startContentSizeObserver();
    rig.flushAnimationFrame();
    expect(range.selected).toBe(body);
    const sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(1);
    expect(sizeFrames[0].params).toEqual({ width: 400, height: 78 });
  });

  it("suppresses viewport-driven incremental growth but reports real content changes", async () => {
    const body = new FakeBox("BODY", { top: 0, height: 0 });
    const child = new FakeBox("DIV", { top: 0, height: 100 });
    body.children = [child];
    const rig = await readyRig({ body });
    rig.setViewport(400, 200);

    rig.runtime.startContentSizeObserver();
    rig.flushAnimationFrame();
    expect(rig.requestFrames("ui/notifications/size-changed")).toHaveLength(1);
    expect(rig.requestFrames("ui/notifications/size-changed")[0].params).toEqual({
      width: 400,
      height: 100,
    });

    // Height and viewport grow by the same delta with unchanged width: suppressed.
    child.setGeometry({ height: 150 });
    rig.setViewport(400, 250);
    FakeResizeObserver.instances[0].trigger();
    rig.flushAnimationFrame();
    expect(rig.requestFrames("ui/notifications/size-changed")).toHaveLength(1);

    // Content-only change is reported.
    child.setGeometry({ height: 160 });
    FakeResizeObserver.instances[0].trigger();
    rig.flushAnimationFrame();
    let sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(2);
    expect(sizeFrames[1].params).toEqual({ width: 400, height: 160 });

    // Width change also reports even when height/viewport deltas match.
    rig.setViewport(500, 260);
    child.setGeometry({ height: 170 });
    FakeResizeObserver.instances[0].trigger();
    rig.flushAnimationFrame();
    sizeFrames = rig.requestFrames("ui/notifications/size-changed");
    expect(sizeFrames).toHaveLength(3);
    expect(sizeFrames[2].params).toEqual({ width: 500, height: 170 });
  });

  it("disconnects observers on pagehide and dispose", async () => {
    const body = new FakeBox("BODY", { top: 0, height: 0 });
    body.children = [new FakeBox("DIV", { top: 0, height: 20 })];
    const rig = await readyRig({ body });

    rig.runtime.startContentSizeObserver();
    const resizeObserver = FakeResizeObserver.instances[0];
    const mutationObserver = FakeMutationObserver.instances[0];
    expect(rig.win.listenerCount("resize")).toBe(1);
    // One listener from the content size observer, one from the Tweak runtime.
    expect(rig.win.listenerCount("pagehide")).toBe(2);
    rig.flushAnimationFrame();
    const initialCount = rig.requestFrames("ui/notifications/size-changed").length;

    rig.win.dispatchEvent({ type: "pagehide", isTrusted: true });
    expect(resizeObserver.disconnected).toBe(true);
    expect(mutationObserver.disconnected).toBe(true);
    expect(rig.win.listenerCount("resize")).toBe(0);
    expect(rig.win.listenerCount("pagehide")).toBe(0);

    resizeObserver.trigger();
    rig.flushAnimationFrame();
    expect(rig.requestFrames("ui/notifications/size-changed")).toHaveLength(initialCount);

    // Starting again after cleanup and then disposing disconnects the new observers.
    FakeResizeObserver.instances = [];
    rig.runtime.startContentSizeObserver();
    expect(FakeResizeObserver.instances).toHaveLength(1);
    rig.runtime.dispose();
    expect(FakeResizeObserver.instances[0].disconnected).toBe(true);
  });

  it("is a no-op when the document has no body or observer hooks", async () => {
    const rig = createRig();
    await rig.runtime.ready;
    rig.runtime.startContentSizeObserver();
    expect(FakeResizeObserver.instances).toHaveLength(0);
  });
});

describe("gen-ui-runtime constants", () => {
  it("matches the vendored Gen UI contract constants", () => {
    const constants = runtimeFactory.constants;
    expect(constants.PROTOCOL_VERSION).toBe("2026-01-26");
    expect(constants.APP_INFO).toEqual({ name: "witcode-gen-ui", version: "1" });
    expect(constants.GEN_UI_GLOBALS_EVENT).toBe(GEN_UI_GLOBALS_EVENT);
    expect(constants.GEN_UI_STATE_CONTEXT_KEY).toBe(GEN_UI_STATE_CONTEXT_KEY);
    expect(constants.GEN_UI_TWEAK_CONTEXT_KEY).toBe(GEN_UI_TWEAK_CONTEXT_KEY);
    expect(constants.GEN_UI_STYLE_CONTEXT_KEY).toBe(GEN_UI_STYLE_CONTEXT_KEY);
    expect(constants.GEN_UI_STATE_METHOD).toBe(GEN_UI_STATE_METHOD);
    expect(constants.GEN_UI_FOLLOW_UP_METHOD).toBe(GEN_UI_FOLLOW_UP_METHOD);
    expect(constants.GEN_UI_TWEAK_METHOD).toBe(GEN_UI_TWEAK_METHOD);
    expect(constants.GEN_UI_PRESENTATION_METHOD).toBe(GEN_UI_PRESENTATION_METHOD);
    expect(constants.GEN_UI_STATE_MAX_BYTES).toBe(GEN_UI_STATE_MAX_BYTES);
    expect(constants.GEN_UI_INITIALIZE_METHOD).toBe("ui/initialize");
    expect(constants.GEN_UI_INITIALIZED_METHOD).toBe("ui/notifications/initialized");
    expect(constants.GEN_UI_HOST_CONTEXT_CHANGED_METHOD).toBe(
      "ui/notifications/host-context-changed",
    );
    expect(constants.GEN_UI_SIZE_CHANGED_METHOD).toBe("ui/notifications/size-changed");
    expect(constants.GEN_UI_OPEN_LINK_METHOD).toBe("ui/open-link");
    expect(constants.GEN_UI_RESOURCE_TEARDOWN_METHOD).toBe("ui/resource-teardown");
    expect(constants.GEN_UI_PING_METHOD).toBe("ping");
    expect(constants.GEN_UI_ERROR_EVENT).toBe("witcode:error");
  });
});
