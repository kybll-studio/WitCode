import { describe, expect, it, vi } from "vitest";
import { GEN_UI_TWEAK_METHOD } from "@witcode/shared/gen-ui";
import "./gen-ui-runtime.js";
import type { GenUiRuntimeFactory, GenUiRuntimeHandle } from "./gen-ui-runtime.js";

const factory = globalThis.__witcodeGenUiRuntime;
if (!factory) throw new Error("gen-ui-runtime.js did not install __witcodeGenUiRuntime");
const runtimeFactory: GenUiRuntimeFactory = factory;

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function waitFor(condition: () => boolean, timeoutMs = 1_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error("timed out waiting for condition");
    await new Promise<void>((resolve) => setTimeout(resolve, 1));
  }
}

async function settle(times = 3): Promise<void> {
  for (let index = 0; index < times; index += 1) await flush();
}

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

interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

class FakeElement extends FakeEventTarget {
  readonly dataset: Record<string, string> = {};
  readonly style = new FakeStyle();
  readonly localName: string;
  readonly rect: Rect = { x: 0, y: 0, width: 0, height: 0 };
  ownerDocument: object | null = null;
  isConnected = true;
  parentElement: FakeElement | null = null;
  previousElementSibling: FakeElement | null = null;
  private readonly attrs: Record<string, string | null>;

  constructor(
    readonly tagName: string,
    attrs: Record<string, string | null> = {},
  ) {
    super();
    this.localName = tagName.toLowerCase();
    this.attrs = { ...attrs };
  }

  get id(): string {
    return this.attrs.id ?? "";
  }

  getAttribute(name: string): string | null {
    return this.attrs[name] ?? null;
  }

  hasAttribute(name: string): boolean {
    return Object.prototype.hasOwnProperty.call(this.attrs, name) && this.attrs[name] !== null;
  }

  setRect(x: number, y: number, width: number, height: number): void {
    this.rect.x = x;
    this.rect.y = y;
    this.rect.width = width;
    this.rect.height = height;
  }

  getBoundingClientRect(): Rect & { top: number; bottom: number; left: number; right: number } {
    return {
      x: this.rect.x,
      y: this.rect.y,
      width: this.rect.width,
      height: this.rect.height,
      top: this.rect.y,
      bottom: this.rect.y + this.rect.height,
      left: this.rect.x,
      right: this.rect.x + this.rect.width,
    };
  }
}

class FakeDocument extends FakeEventTarget {
  readonly documentElement = new FakeElement("HTML");
  readonly initialElement = { textContent: "null" };

  getElementById(id: string): { textContent: string } | null {
    return id === "witcode-gen-ui-initial-state" ? this.initialElement : null;
  }
}

class FakeWindow extends FakeEventTarget {
  CSS?: { escape(value: string): string };
  reportError?: (error: unknown) => void;
}

class FakeMutationObserver {
  static instances: FakeMutationObserver[] = [];
  target: unknown = null;
  options: unknown = null;
  disconnected = false;

  constructor(private readonly callback: () => void) {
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

function defaultInitializeResult(): any {
  return {
    protocolVersion: "2026-01-26",
    hostInfo: { name: "witcode-gen-ui", version: "1" },
    hostCapabilities: { openLinks: {}, experimental: { "witcode/gen-ui": {} } },
    hostContext: {
      displayMode: "inline",
      theme: "dark",
      styles: { variables: {} },
      "witcode/genUiTweaks": { active: false, selection: null, changes: [] },
    },
  };
}

interface RigOptions {
  cssEscape?: boolean;
  autoInitialize?: boolean;
}

function createRig(options: RigOptions = {}) {
  FakeMutationObserver.instances = [];
  const frames: any[] = [];
  const hostHandlers = new Map<string, (params: any, frame: any) => any>();
  const deferredMethods = new Set<string>();
  const pendingRequests: any[] = [];

  const win = new FakeWindow();
  if (options.cssEscape) {
    win.CSS = { escape: (value: string) => value };
  }
  const doc = new FakeDocument();
  const parent = {
    postMessage(message: any): void {
      frames.push(message);
      if (!message || typeof message !== "object") return;
      if (message.method === "ui/initialize" && message.id !== undefined && message.id !== null) {
        if (options.autoInitialize === false) return;
        respond(message.id, defaultInitializeResult());
        return;
      }
      if (typeof message.method === "string" && message.id !== undefined && message.id !== null) {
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
            const rpcError = (result as { __rpcError: { code?: number; message?: string } }).__rpcError;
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
    const event: any = { type: "message", source, data: message };
    Object.defineProperty(event, "isTrusted", { value: true });
    win.dispatchEvent(event);
  }

  // Mirrors a sandbox page forging `new MessageEvent("message", { source, data })`.
  function sendSyntheticMessage(data: unknown, source: any = parent): void {
    win.dispatchEvent({ type: "message", source, data, isTrusted: false });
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

  const runtime = runtimeFactory.create({
    parent,
    win,
    doc,
    tweakGlobal: win,
    Element: FakeElement,
    CustomEvent: FakeCustomEvent,
    HTMLAnchorElement: FakeElement,
    MutationObserver: FakeMutationObserver,
    WeakRef,
  });

  function createElement(
    tagName: string,
    attrs: Record<string, string | null> = {},
    overrides: { ownerDocument?: object | null; parentElement?: FakeElement | null; previousElementSibling?: FakeElement | null } = {},
  ): FakeElement {
    const element = new FakeElement(tagName, attrs);
    element.ownerDocument =
      Object.prototype.hasOwnProperty.call(overrides, "ownerDocument")
        ? (overrides.ownerDocument as object | null)
        : doc;
    element.parentElement = overrides.parentElement ?? null;
    element.previousElementSibling = overrides.previousElementSibling ?? null;
    return element;
  }

  function echoTweak(params: any): any {
    if (params?.type === "register" || params?.type === "update") {
      return { annotationControls: params.annotationControls };
    }
    return {};
  }

  return {
    frames,
    parent,
    win,
    doc,
    runtime,
    errors,
    globalsEvents,
    pendingRequests,
    sendFromHost,
    sendSyntheticMessage,
    respond,
    respondError,
    createElement,
    echoTweak,
    setHandler(method: string, handler: (params: any, frame: any) => any): void {
      hostHandlers.set(method, handler);
    },
    defer(method: string, on = true): void {
      if (on) deferredMethods.add(method);
      else deferredMethods.delete(method);
    },
    clearFrames(): void {
      frames.length = 0;
    },
    tweakFrames(): any[] {
      return frames.filter((frame) => frame && frame.method === GEN_UI_TWEAK_METHOD);
    },
    tweakParams(): any[] {
      return frames
        .filter((frame) => frame && frame.method === GEN_UI_TWEAK_METHOD)
        .map((frame) => frame.params);
    },
    api(): any {
      return (win as any).Tweak;
    },
    hostContextChanged(params: unknown): void {
      sendFromHost({
        jsonrpc: "2.0",
        method: "ui/notifications/host-context-changed",
        params,
      });
    },
  };
}

async function readyRig(options: RigOptions = {}) {
  const rig = createRig(options);
  await rig.runtime.ready;
  await settle();
  rig.clearFrames();
  rig.setHandler(GEN_UI_TWEAK_METHOD, rig.echoTweak);
  return rig;
}

function annotationEvent(changes: any[], extra: { active?: boolean; selection?: unknown } = {}) {
  return {
    active: extra.active ?? true,
    selection: extra.selection ?? null,
    changes,
  };
}

/* ------------------------------ tests ------------------------------ */

describe("gen-ui-runtime Tweak installation", () => {
  it("installs Tweak on globalThis and validates component containers", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    expect(typeof Tweak).toBe("function");
    const container = rig.createElement("div");
    const tweak = new Tweak({ container, onChange: () => {} });
    expect(tweak.supported).toBe(true);
    expect(() => new Tweak({ container: {}, onChange: () => {} })).toThrow(
      /component element/,
    );
    expect(
      () => new Tweak({ container: rig.createElement("div", {}, { ownerDocument: null }), onChange: () => {} }),
    ).toThrow(/component element/);
    await rig.runtime.ready;
  });

  it("installs Tweak synchronously and queues requests until the handshake completes", async () => {
    const rig = createRig({ autoInitialize: false });
    const Tweak = rig.api();
    // Available before ui/initialize resolves so page scripts can bind controls.
    expect(typeof Tweak).toBe("function");
    const state = { on: true };
    const tweak = new Tweak({ container: rig.createElement("div"), onChange: () => {} });
    expect(tweak.supported).toBe(true);
    tweak.addToggle(state, "on", { label: "Enabled" });
    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);

    rig.setHandler(GEN_UI_TWEAK_METHOD, rig.echoTweak);
    const initializeFrame = rig.frames.find((frame) => frame.method === "ui/initialize");
    expect(initializeFrame).toBeDefined();
    rig.respond(initializeFrame.id, defaultInitializeResult());
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();
    expect(rig.tweakParams()[0]).toMatchObject({
      type: "register",
      registrationId: "tweak-1",
      annotationControls: {
        controlsMode: "replace",
        controls: [
          {
            type: "toggle",
            label: "Enabled",
            currentValue: true,
            callback: "tweak-1-1",
          },
        ],
      },
    });
  });

  it("registers controls with Tweak messages and updates accepted controls", async () => {
    const rig = await readyRig({ cssEscape: true });
    const Tweak = rig.api();
    const state = { radius: 18, accent: "#7c3aed", playing: true, theme: "dark" };
    const onChange = vi.fn();
    const container = rig.createElement("div", { id: "music-player", "aria-label": "Music player" });
    container.setRect(10, 20, 300, 200);
    const tweak = new Tweak({ container, onChange });
    expect(
      tweak.addSlider(state, "radius", {
        label: "Corner radius",
        min: 0,
        max: 40,
        unit: "px",
        reference: "player.radius",
      }),
    ).toBe(tweak);
    tweak.addColorPicker(state, "accent", { label: "Accent", reference: "--player-accent" });
    tweak.addToggle(state, "playing", { label: "Playing" });
    tweak.addSelect(state, "theme", {
      label: "Theme",
      options: ["light", { label: "Dark", value: "dark" }],
    });
    await waitFor(() => rig.tweakFrames().length >= 4);
    await settle();

    const params = rig.tweakParams();
    expect(params).toHaveLength(4);
    expect(params[0]).toEqual({
      type: "register",
      registrationId: "tweak-1",
      annotationControls: {
        controlsMode: "replace",
        controls: [
          {
            type: "range",
            label: "Corner radius (px)",
            reference: "player.radius",
            currentValue: 18,
            min: 0,
            max: 40,
            step: 1,
            callback: "tweak-1-1",
          },
        ],
      },
      targets: [
        {
          id: "1",
          label: "Music player",
          selector: "#music-player",
          tagName: "div",
          rect: { x: 10, y: 20, width: 300, height: 200 },
        },
      ],
    });
    expect(params[1]).toMatchObject({
      type: "update",
      registrationId: "tweak-1",
      annotationControls: {
        controlsMode: "replace",
        controls: [
          { callback: "tweak-1-1", type: "range" },
          {
            callback: "tweak-1-2",
            type: "color",
            label: "Accent",
            reference: "--player-accent",
            currentValue: "#7c3aed",
          },
        ],
      },
    });
    expect(params[2].annotationControls.controls.map((control: any) => control.callback)).toEqual([
      "tweak-1-1",
      "tweak-1-2",
      "tweak-1-3",
    ]);
    const allControls = params[3].annotationControls.controls;
    expect(allControls.map((control: any) => control.callback)).toEqual([
      "tweak-1-1",
      "tweak-1-2",
      "tweak-1-3",
      "tweak-1-4",
    ]);
    expect(allControls[2]).toMatchObject({
      type: "toggle",
      label: "Playing",
      currentValue: true,
    });
    expect(allControls[3]).toEqual({
      type: "select",
      label: "Theme",
      currentValue: "dark",
      options: [
        { label: "light", value: "light" },
        { label: "Dark", value: "dark" },
      ],
      callback: "tweak-1-4",
    });
    expect(onChange).not.toHaveBeenCalled();
  });

  it("builds target snapshots from sanitized labels, selectors, and shared container ids", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const section = rig.createElement("section");
    const sibling = rig.createElement("div", {}, { parentElement: section });
    const container = rig.createElement(
      "div",
      { title: "  Tab" + String.fromCharCode(0) + "  one  " },
      { parentElement: section, previousElementSibling: sibling },
    );
    container.setRect(1, 2, 3, 4);
    const longLabel = "x".repeat(100);
    const state = { tab: 2, on: true };
    const first = new Tweak({ container, onChange: () => {} });
    first.addSlider(state, "tab", { label: longLabel, min: 0, max: 5 });
    const second = new Tweak({ container, onChange: () => {} });
    second.addToggle(state, "on", { label: "Enabled" });
    const otherContainer = rig.createElement("aside", { "aria-label": "Second" });
    const third = new Tweak({ container: otherContainer, onChange: () => {} });
    third.addToggle(state, "on", { label: "Other" });

    await waitFor(() => rig.tweakFrames().length >= 3);
    await settle();
    const params = rig.tweakParams();
    expect(params[0].registrationId).toBe("tweak-1");
    expect(params[0].targets[0]).toEqual({
      id: "1",
      label: "Tab one",
      selector: "section:nth-of-type(1) > div:nth-of-type(2)",
      tagName: "div",
      rect: { x: 1, y: 2, width: 3, height: 4 },
    });
    // The label of the slider itself is not truncated by the runtime; the host
    // rejects over-long labels, mirroring the upstream behavior.
    expect(params[0].annotationControls.controls[0].label).toBe(longLabel);
    expect(params[1].registrationId).toBe("tweak-2");
    expect(params[1].targets[0].id).toBe("1");
    expect(params[2].registrationId).toBe("tweak-3");
    expect(params[2].targets[0].id).toBe("2");
    expect(params[2].targets[0].label).toBe("Second");
  });

  it("validates current values, panel/control caps, and payload size", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state: Record<string, any> = { color: "not-a-color", level: 5, on: true };
    const container = rig.createElement("div");
    const tweak = new Tweak({ container, onChange: () => {} });
    expect(() => tweak.addColorPicker(state, "color")).toThrow(/valid current value/);
    expect(() => tweak.addSlider(state, "on", { min: 0, max: 10 })).toThrow(
      /valid current value/,
    );
    for (let index = 0; index < 12; index += 1) {
      state["n" + index] = index;
      tweak.addSlider(state, "n" + index, { min: 0, max: 20 });
    }
    state.extra = 1;
    expect(() => tweak.addSlider(state, "extra", { min: 0, max: 20 })).toThrow(
      /Too many Tweak controls/,
    );

    const oversized = new Tweak({ container, onChange: () => {} });
    expect(() =>
      oversized.addToggle(state, "on", { label: "x".repeat(16_500) }),
    ).toThrow(/maximum size/);

    // 64 panels are allowed; the 65th panel cannot register.
    tweak.dispose();
    await settle();
    const panelState = { on: true };
    const instances: any[] = [];
    for (let index = 0; index < 64; index += 1) {
      const instance = new Tweak({ container: rig.createElement("div"), onChange: () => {} });
      expect(() => instance.addToggle(panelState, "on", { label: "Toggle" })).not.toThrow();
      instances.push(instance);
    }
    const overflow = new Tweak({ container: rig.createElement("div"), onChange: () => {} });
    expect(() => overflow.addToggle(panelState, "on", { label: "Toggle" })).toThrow(
      /Too many Tweak controls/,
    );
    await settle();
    rig.runtime.dispose();
    expect(instances).toHaveLength(64);
  });
});

describe("gen-ui-runtime Tweak previews and annotation", () => {
  it("applies and resets visualizationAnnotation previews through set_globals", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { radius: 18 };
    const renders: number[] = [];
    const onChange = vi.fn(() => {
      renders.push(state.radius);
    });
    const container = rig.createElement("div", { "aria-label": "Player" });
    const tweak = new Tweak({ container, onChange });
    tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 40 });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();
    expect(state.radius).toBe(18);

    rig.hostContextChanged({
      "witcode/genUiTweaks": annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 18, value: 30 },
          ],
        },
      ]),
    });
    expect(state.radius).toBe(30);
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(renders).toEqual([30]);

    // Invalid edits (wrong previous value, out-of-range value, wrong target)
    // are never applied; with no valid preview left the value resets to the
    // accepted currentValue.
    rig.hostContextChanged({
      "witcode/genUiTweaks": annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 10, value: 5 },
            { callback: "tweak-1-1", previousValue: 18, value: 99 },
          ],
        },
        {
          registrationId: "tweak-1",
          targetId: "9",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 18, value: 5 },
          ],
        },
      ]),
    });
    expect(state.radius).toBe(18);
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(renders).toEqual([30, 18]);

    // A new valid preview applies, and empty changes reset it again.
    rig.hostContextChanged({
      "witcode/genUiTweaks": annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 18, value: 25 },
          ],
        },
      ]),
    });
    expect(state.radius).toBe(25);
    expect(onChange).toHaveBeenCalledTimes(3);
    rig.hostContextChanged({ "witcode/genUiTweaks": annotationEvent([]) });
    expect(state.radius).toBe(18);
    expect(onChange).toHaveBeenCalledTimes(4);
    expect(renders).toEqual([30, 18, 25, 18]);

    // Malformed annotation payloads in witcode:set_globals are ignored.
    rig.win.dispatchEvent(
      new FakeCustomEvent("witcode:set_globals", {
        detail: { globals: { visualizationAnnotation: { active: "yes", changes: [] } } },
      }),
    );
    expect(state.radius).toBe(18);
    expect(rig.errors).toHaveLength(0);
  });

  it("ignores synthetic witcode:set_globals events while host context updates still apply", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { radius: 18 };
    const onChange = vi.fn();
    const container = rig.createElement("div", { "aria-label": "Player" });
    const tweak = new Tweak({ container, onChange });
    tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 40 });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();

    const validAnnotation = (value: number) =>
      annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 18, value },
          ],
        },
      ]);

    rig.hostContextChanged({ "witcode/genUiTweaks": validAnnotation(30) });
    expect(state.radius).toBe(30);
    expect(onChange).toHaveBeenCalledTimes(1);

    // Synthetic events (CustomEvent and plain objects) cannot drive annotation.
    rig.win.dispatchEvent(
      new FakeCustomEvent("witcode:set_globals", {
        detail: { globals: { visualizationAnnotation: validAnnotation(12) } },
      }),
    );
    rig.win.dispatchEvent({
      type: "witcode:set_globals",
      isTrusted: false,
      detail: { globals: { visualizationAnnotation: validAnnotation(14) } },
    });
    expect(state.radius).toBe(30);
    expect(onChange).toHaveBeenCalledTimes(1);

    // A later host context update still applies and resets previews.
    rig.hostContextChanged({ "witcode/genUiTweaks": validAnnotation(25) });
    expect(state.radius).toBe(25);
    expect(onChange).toHaveBeenCalledTimes(2);
  });

  it("ignores synthetic message events that forge host-context-changed annotations", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { radius: 18 };
    const onChange = vi.fn();
    const container = rig.createElement("div", { "aria-label": "Player" });
    const tweak = new Tweak({ container, onChange });
    tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 40 });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();

    const validAnnotation = (value: number) =>
      annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 18, value },
          ],
        },
      ]);

    // Trusted host context applies the annotation preview.
    rig.hostContextChanged({ "witcode/genUiTweaks": validAnnotation(30) });
    expect(state.radius).toBe(30);
    expect(onChange).toHaveBeenCalledTimes(1);
    const globalsCount = rig.globalsEvents.length;

    // A sandbox page cannot forge source === parent with a trusted MessageEvent.
    const forged = {
      jsonrpc: "2.0",
      method: "ui/notifications/host-context-changed",
      params: { "witcode/genUiTweaks": validAnnotation(12) },
    };
    rig.sendSyntheticMessage(forged);
    rig.win.dispatchEvent({ type: "message", source: rig.parent, data: forged });
    await settle();
    expect(state.radius).toBe(30);
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(rig.globalsEvents).toHaveLength(globalsCount);

    // A later trusted host context update still applies and resets previews.
    rig.hostContextChanged({ "witcode/genUiTweaks": validAnnotation(25) });
    expect(state.radius).toBe(25);
    expect(onChange).toHaveBeenCalledTimes(2);
  });

  it("keeps previews for in-flight updates without recapturing edited values", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { radius: 10, gap: 4 };
    const onChange = vi.fn();
    const container = rig.createElement("div");
    const tweak = new Tweak({ container, onChange });
    tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 40 });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();

    rig.hostContextChanged({
      "witcode/genUiTweaks": annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 10, value: 22 },
          ],
        },
      ]),
    });
    expect(state.radius).toBe(22);
    expect(onChange).toHaveBeenCalledTimes(1);

    rig.defer(GEN_UI_TWEAK_METHOD);
    tweak.addSlider(state, "gap", { label: "Gap", min: 0, max: 20 });
    await settle();
    expect(rig.pendingRequests).toHaveLength(1);
    expect(rig.pendingRequests[0].params.type).toBe("update");

    // A newer preview arrives while the update is in flight. The runtime keeps
    // the already accepted preview instead of recapturing edited values.
    rig.hostContextChanged({
      "witcode/genUiTweaks": annotationEvent([
        {
          registrationId: "tweak-1",
          targetId: "1",
          annotationControlChanges: [
            { callback: "tweak-1-1", previousValue: 10, value: 35 },
          ],
        },
      ]),
    });
    expect(state.radius).toBe(22);
    expect(onChange).toHaveBeenCalledTimes(1);

    rig.respond(rig.pendingRequests[0].id, {
      annotationControls: {
        controlsMode: "replace",
        controls: rig.pendingRequests[0].params.annotationControls.controls,
      },
    });
    rig.defer(GEN_UI_TWEAK_METHOD, false);
    await settle();
    // After acknowledgement the latest accepted preview is applied; it never
    // drops back to currentValue in between.
    expect(state.radius).toBe(35);
    expect(onChange).toHaveBeenCalledTimes(2);
  });
});

describe("gen-ui-runtime Tweak selection and escape", () => {
  async function setupActiveSelection() {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { radius: 12, on: false };
    const container = rig.createElement("div", { "aria-label": "Card" });
    const tweak = new Tweak({ container, onChange: () => {} });
    tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 20 });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();
    rig.hostContextChanged({
      "witcode/genUiTweaks": annotationEvent([], { active: true }),
    });
    rig.clearFrames();
    return { rig, container, tweak, state };
  }

  function pointerEvent(
    type: string,
    path: any[],
    overrides: Record<string, unknown> = {},
  ): any {
    const event: any = {
      type,
      button: 0,
      defaultPrevented: false,
      isTrusted: true,
      preventDefault: vi.fn(() => {
        event.defaultPrevented = true;
      }),
      stopImmediatePropagation: vi.fn(),
      composedPath: () => path,
      ...overrides,
    };
    return event;
  }

  it("selects a bound component on click and intercepts pointer events", async () => {
    const { rig, container } = await setupActiveSelection();
    const outside = rig.createElement("div");

    const pointerdown = pointerEvent("pointerdown", [container]);
    rig.win.dispatchEvent(pointerdown);
    expect(pointerdown.preventDefault).toHaveBeenCalledTimes(1);
    expect(pointerdown.stopImmediatePropagation).toHaveBeenCalledTimes(1);
    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);

    const click = pointerEvent("click", [container]);
    rig.win.dispatchEvent(click);
    expect(click.preventDefault).toHaveBeenCalledTimes(1);
    expect(click.stopImmediatePropagation).toHaveBeenCalledTimes(1);
    await settle();
    expect(rig.tweakParams()).toEqual([
      { type: "select", registrationId: "tweak-1", targetId: "1" },
    ]);

    const outsidePointer = pointerEvent("pointerdown", [outside]);
    rig.win.dispatchEvent(outsidePointer);
    expect(outsidePointer.preventDefault).not.toHaveBeenCalled();
    expect(outsidePointer.stopImmediatePropagation).not.toHaveBeenCalled();

    // Clicking outside closes the active selection with an escape message.
    const outsideClick = pointerEvent("click", [outside]);
    rig.win.dispatchEvent(outsideClick);
    await settle();
    expect(rig.tweakParams().at(-1)).toEqual({ type: "escape" });

    // Once inactive, pointer events are ignored.
    rig.clearFrames();
    const ignored = pointerEvent("click", [container]);
    rig.win.dispatchEvent(ignored);
    expect(ignored.preventDefault).not.toHaveBeenCalled();
    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);
  });

  it("ignores synthetic pointer, click, and Escape events from page scripts", async () => {
    const { rig, container } = await setupActiveSelection();
    const outside = rig.createElement("div");

    const pointerdown = pointerEvent("pointerdown", [container], { isTrusted: false });
    rig.win.dispatchEvent(pointerdown);
    expect(pointerdown.preventDefault).not.toHaveBeenCalled();
    expect(pointerdown.stopImmediatePropagation).not.toHaveBeenCalled();

    const boundClick = pointerEvent("click", [container], { isTrusted: false });
    rig.win.dispatchEvent(boundClick);
    expect(boundClick.preventDefault).not.toHaveBeenCalled();
    expect(boundClick.stopImmediatePropagation).not.toHaveBeenCalled();

    const outsideClick = pointerEvent("click", [outside], { isTrusted: false });
    rig.win.dispatchEvent(outsideClick);
    expect(outsideClick.preventDefault).not.toHaveBeenCalled();

    const syntheticEscape = {
      type: "keydown",
      key: "Escape",
      defaultPrevented: false,
      isComposing: false,
      isTrusted: false,
      preventDefault: vi.fn(),
    };
    rig.win.dispatchEvent(syntheticEscape);
    expect(syntheticEscape.preventDefault).not.toHaveBeenCalled();
    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);

    // The selection remains active and still responds to trusted input.
    const trustedClick = pointerEvent("click", [container]);
    rig.win.dispatchEvent(trustedClick);
    await settle();
    expect(rig.tweakParams()).toEqual([
      { type: "select", registrationId: "tweak-1", targetId: "1" },
    ]);
  });

  it("closes an active selection on Escape keydown and ignores composed/prevented keys", async () => {
    const { rig } = await setupActiveSelection();

    const composed = {
      type: "keydown",
      key: "Escape",
      defaultPrevented: false,
      isComposing: true,
      isTrusted: true,
      preventDefault: vi.fn(),
    };
    rig.win.dispatchEvent(composed);
    expect(composed.preventDefault).not.toHaveBeenCalled();

    const prevented = {
      type: "keydown",
      key: "Escape",
      defaultPrevented: true,
      isComposing: false,
      isTrusted: true,
      preventDefault: vi.fn(),
    };
    rig.win.dispatchEvent(prevented);
    expect(prevented.preventDefault).not.toHaveBeenCalled();

    const other = {
      type: "keydown",
      key: "Enter",
      defaultPrevented: false,
      isComposing: false,
      isTrusted: true,
      preventDefault: vi.fn(),
    };
    rig.win.dispatchEvent(other);
    expect(other.preventDefault).not.toHaveBeenCalled();

    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);

    const escape = {
      type: "keydown",
      key: "Escape",
      defaultPrevented: false,
      isComposing: false,
      isTrusted: true,
      preventDefault: vi.fn(),
    };
    rig.win.dispatchEvent(escape);
    expect(escape.preventDefault).toHaveBeenCalledTimes(1);
    await settle();
    expect(rig.tweakParams()).toEqual([{ type: "escape" }]);

    const ignored = pointerEvent("pointerdown", [rig.createElement("div")]);
    rig.win.dispatchEvent(ignored);
    expect(ignored.preventDefault).not.toHaveBeenCalled();
  });
});

describe("gen-ui-runtime Tweak lifecycle", () => {
  it("queues dispose after pending requests and rejects bindings after dispose", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { on: true };
    const container = rig.createElement("div");
    const tweak = new Tweak({ container, onChange: () => {} });
    rig.defer(GEN_UI_TWEAK_METHOD);
    tweak.addToggle(state, "on", { label: "Enabled" });
    await settle();
    expect(rig.tweakParams().map((params) => params.type)).toEqual(["register"]);
    expect(rig.pendingRequests).toHaveLength(1);

    tweak.dispose();
    await settle();
    // The dispose message waits for the pending register acknowledgement.
    expect(rig.tweakParams().map((params) => params.type)).toEqual(["register"]);
    expect(() => tweak.addToggle(state, "on", { label: "Again" })).toThrow(
      /Tweak has been disposed/,
    );

    rig.respond(rig.pendingRequests[0].id, {
      annotationControls: {
        controlsMode: "replace",
        controls: rig.pendingRequests[0].params.annotationControls.controls,
      },
    });
    rig.defer(GEN_UI_TWEAK_METHOD, false);
    await waitFor(() => rig.tweakFrames().length >= 2);
    expect(rig.tweakParams()[1]).toEqual({ type: "dispose", registrationId: "tweak-1" });
  });

  it("drops rejected bindings without leaking them into later updates", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { radius: 5, gap: 2, pad: 1 };
    const container = rig.createElement("div");
    const tweak = new Tweak({ container, onChange: () => {} });
    let rejectNext = false;
    rig.setHandler(GEN_UI_TWEAK_METHOD, (params: any) => {
      if (rejectNext) return { __rpcError: { code: -32000, message: "rejected" } };
      return rig.echoTweak(params);
    });
    tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 20 });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();

    rejectNext = true;
    tweak.addSlider(state, "gap", { label: "Gap", min: 0, max: 20 });
    await waitFor(() => rig.tweakFrames().length >= 2);
    await settle();
    rejectNext = false;
    tweak.addSlider(state, "pad", { label: "Padding", min: 0, max: 20 });
    await waitFor(() => rig.tweakFrames().length >= 3);
    await settle();
    const last = rig.tweakParams().at(-1);
    expect(last.type).toBe("update");
    expect(last.annotationControls.controls.map((control: any) => control.label)).toEqual([
      "Radius",
      "Padding",
    ]);
  });

  it("disposes panels whose container was removed and closes active selections", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { on: true };
    const container = rig.createElement("div", { "aria-label": "Card" });
    const tweak = new Tweak({ container, onChange: () => {} });
    tweak.addToggle(state, "on", { label: "Enabled" });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();
    expect(FakeMutationObserver.instances).toHaveLength(1);
    const observer = FakeMutationObserver.instances[0];
    expect(observer.target).toBe(rig.doc);
    expect(observer.options).toEqual({ childList: true, subtree: true });

    rig.hostContextChanged({
      "witcode/genUiTweaks": {
        active: true,
        selection: { registrationId: "tweak-1", targetId: "1" },
        changes: [],
      },
    });
    container.isConnected = false;
    observer.trigger();
    await waitFor(() => rig.tweakFrames().length >= 3);
    await settle();
    const types = rig.tweakParams().map((params) => params.type);
    expect(types).toContain("escape");
    expect(types).toContain("dispose");

    rig.clearFrames();
    observer.trigger();
    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);
    expect(() => tweak.addToggle(state, "on", { label: "Again" })).toThrow(
      /Tweak has been disposed/,
    );
  });

  it("stops on trusted pagehide, becomes inert, and cleans up on runtime dispose", async () => {
    const rig = await readyRig();
    const Tweak = rig.api();
    const state = { on: true };
    const container = rig.createElement("div");
    const tweak = new Tweak({ container, onChange: () => {} });
    tweak.addToggle(state, "on", { label: "Enabled" });
    await waitFor(() => rig.tweakFrames().length >= 1);
    await settle();
    expect(rig.win.listenerCount("pagehide")).toBe(1);
    // The harness itself also listens for witcode:set_globals.
    expect(rig.win.listenerCount("witcode:set_globals")).toBe(2);

    // Non-trusted pagehide does not stop the runtime.
    rig.win.dispatchEvent({ type: "pagehide", isTrusted: false });
    expect(tweak.supported).toBe(true);
    expect(rig.win.listenerCount("pagehide")).toBe(1);

    rig.clearFrames();
    rig.win.dispatchEvent({ type: "pagehide", isTrusted: true });
    await settle();
    expect(tweak.supported).toBe(false);
    expect(rig.tweakParams().map((params) => params.type)).toContain("dispose");
    expect(() => tweak.addToggle(state, "on", { label: "Again" })).toThrow(
      /Tweak has been disposed/,
    );
    expect(rig.win.listenerCount("pagehide")).toBe(0);
    expect(rig.win.listenerCount("pointerdown")).toBe(0);
    expect(rig.win.listenerCount("mousedown")).toBe(0);
    expect(rig.win.listenerCount("keydown")).toBe(0);
    expect(rig.win.listenerCount("witcode:set_globals")).toBe(1);
    // The core runtime keeps its own click listener for anchor interception.
    expect(rig.win.listenerCount("click")).toBe(1);

    rig.clearFrames();
    const inert = new Tweak({ container: rig.createElement("div"), onChange: () => {} });
    expect(inert.supported).toBe(false);
    expect(inert.addSlider(state, "on", { min: 0, max: 1 })).toBe(inert);
    expect(inert.addSelect(state, "on", { options: ["a"] })).toBe(inert);
    expect(() => inert.dispose()).not.toThrow();
    await settle();
    expect(rig.tweakFrames()).toHaveLength(0);

    // Runtime dispose disconnects the mutation observer for another rig.
    const second = await readyRig();
    const SecondTweak = second.api();
    const secondTweak = new SecondTweak({
      container: second.createElement("div"),
      onChange: () => {},
    });
    secondTweak.addToggle(state, "on", { label: "Enabled" });
    await waitFor(() => second.tweakFrames().length >= 1);
    await settle();
    expect(FakeMutationObserver.instances).toHaveLength(1);
    second.runtime.dispose();
    expect(FakeMutationObserver.instances[0].disconnected).toBe(true);
    expect(secondTweak.supported).toBe(false);
    expect(second.win.listenerCount("witcode:set_globals")).toBe(1);
    expect(second.win.listenerCount("pointerdown")).toBe(0);
  });

  it("treats malformed or schema-invalid host results as rejections", async () => {
    const invalidResults: unknown[] = [
      null,
      { unexpected: true },
      { annotationControls: "nope" },
      { annotationControls: { controlsMode: "append", controls: [] } },
      { annotationControls: { controlsMode: "replace", controls: [] } },
      {
        annotationControls: {
          controlsMode: "replace",
          controls: [
            {
              type: "range",
              callback: "",
              label: "Radius",
              currentValue: 5,
              min: 0,
              max: 10,
              step: 1,
            },
          ],
        },
      },
      {
        annotationControls: {
          controlsMode: "replace",
          controls: [
            {
              type: "color",
              callback: "tweak-1-1",
              label: "Accent",
              currentValue: "red",
            },
          ],
        },
      },
    ];
    for (const invalid of invalidResults) {
      const rig = await readyRig();
      rig.setHandler(GEN_UI_TWEAK_METHOD, () => invalid);
      const Tweak = rig.api();
      const state = { radius: 5 };
      const tweak = new Tweak({ container: rig.createElement("div"), onChange: () => {} });
      tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 10 });
      await waitFor(() => rig.tweakFrames().length >= 2);
      await settle();
      expect(rig.tweakParams().map((params) => params.type)).toEqual([
        "register",
        "dispose",
      ]);
      expect(() => tweak.addSlider(state, "radius", { label: "Radius", min: 0, max: 10 })).toThrow(
        /Tweak has been disposed/,
      );
      rig.runtime.dispose();
    }
  });
});
