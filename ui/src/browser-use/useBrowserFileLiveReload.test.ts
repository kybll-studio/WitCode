import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { IFileService, IFileWatcherService } from "@witcode/services";
import type { FileWatchEvent } from "@witcode/shared";

const h = vi.hoisted(() => {
  type EffectSlot = {
    kind: "effect";
    deps: unknown[] | undefined;
    cleanup: (() => void) | null;
  };
  type HookSlot =
    | { kind: "state"; value: unknown }
    | { kind: "ref"; value: { current: unknown } }
    | EffectSlot;

  const depsEqual = (left: unknown[] | undefined, right: unknown[] | undefined): boolean => {
    if (!left || !right) return left === right;
    return left.length === right.length && left.every((value, index) => Object.is(value, right[index]));
  };

  const hook = {
    slots: [] as HookSlot[],
    cursor: 0,
    pending: [] as Array<{ slot: EffectSlot; fn: () => unknown; deps: unknown[] | undefined }>,
    dirty: false,
    reset() {
      this.slots = [];
      this.cursor = 0;
      this.pending = [];
      this.dirty = false;
    },
    begin() {
      this.cursor = 0;
      this.pending = [];
    },
    useState(initial: unknown) {
      const index = this.cursor++;
      if (!(index in this.slots)) {
        this.slots[index] = {
          kind: "state",
          value: typeof initial === "function" ? (initial as () => unknown)() : initial,
        };
      }
      const slot = this.slots[index] as Extract<HookSlot, { kind: "state" }>;
      const setState = (next: unknown) => {
        const value =
          typeof next === "function" ? (next as (prev: unknown) => unknown)(slot.value) : next;
        if (!Object.is(value, slot.value)) {
          slot.value = value;
          this.dirty = true;
        }
      };
      return [slot.value, setState];
    },
    useRef(initial: unknown) {
      const index = this.cursor++;
      if (!(index in this.slots)) {
        this.slots[index] = { kind: "ref", value: { current: initial } };
      }
      return (this.slots[index] as Extract<HookSlot, { kind: "ref" }>).value;
    },
    useEffect(fn: () => unknown, deps: unknown[] | undefined) {
      const index = this.cursor++;
      let slot = this.slots[index];
      if (!slot) {
        slot = { kind: "effect", deps: undefined, cleanup: null };
        this.slots[index] = slot;
      }
      if (slot.kind !== "effect") throw new Error("hook slot type mismatch");
      if (!depsEqual(slot.deps, deps)) this.pending.push({ slot, fn, deps });
    },
    unmount() {
      for (const slot of this.slots) {
        if (slot.kind === "effect" && slot.cleanup) {
          slot.cleanup();
          slot.cleanup = null;
        }
      }
    },
  };

  return { hook };
});

vi.mock("react", () => ({
  useState: (initial: unknown) => h.hook.useState(initial),
  useRef: (initial: unknown) => h.hook.useRef(initial),
  useEffect: (fn: () => unknown, deps?: unknown[]) => h.hook.useEffect(fn, deps),
}));

vi.mock("@/embeddedBrowserHelpers.js", () => ({
  safeWebviewCall: (run: () => unknown) => {
    try {
      return run();
    } catch {
      return undefined;
    }
  },
}));

vi.mock("@/logger.js", () => ({
  logger: { warn: vi.fn(), error: vi.fn(), info: vi.fn(), debug: vi.fn() },
}));

import {
  reloadBrowserLiveReloadPage,
  useBrowserFileLiveReload,
  type BrowserLiveReloadWebview,
} from "@/browser-use/useBrowserFileLiveReload.js";

type HookProps = Parameters<typeof useBrowserFileLiveReload>[0];

const CURRENT_URL = "file:///C:/work/index.html";
const MAIN_PATH = "C:/work/index.html";
const WORK_DIR = "C:/work";

let lastProps: HookProps | null = null;

function renderHook(props: HookProps): void {
  h.hook.begin();
  lastProps = props;
  useBrowserFileLiveReload(props);
  const pending = h.hook.pending.splice(0);
  for (const effect of pending) {
    if (effect.slot.cleanup) effect.slot.cleanup();
    const cleanup = effect.fn();
    effect.slot.cleanup = typeof cleanup === "function" ? (cleanup as () => void) : null;
    effect.slot.deps = effect.deps;
  }
}

async function settleHook(): Promise<void> {
  for (let pass = 0; pass < 8; pass += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    if (h.hook.dirty && lastProps) {
      h.hook.dirty = false;
      renderHook(lastProps);
    }
  }
}

function createFixture(executeJavaScript?: (code: string) => Promise<unknown>) {
  let mtimeMs = 1;
  let changeHandler: ((event: FileWatchEvent) => void) | undefined;
  const fileService = {
    stat: vi.fn(async () => ({ mtimeMs, size: 10 })),
    readDesignSourceFile: vi.fn(async () => ({ content: "<html>v1</html>" })),
  } as unknown as IFileService;
  const fileWatcherService = {
    watch: vi.fn(async () => ({ id: "watcher-1" })),
    onDynamicChange: vi.fn(() => (handler: (event: FileWatchEvent) => void) => {
      changeHandler = handler;
      return { dispose: vi.fn() };
    }),
    unwatch: vi.fn(async () => {}),
  } as unknown as IFileWatcherService;
  const execute = vi.fn(
    executeJavaScript ??
      ((code: string) => {
        if (code.includes("window.scrollX")) return Promise.resolve({ x: 0, y: 0 });
        return Promise.resolve([]);
      }),
  );
  const webview = {
    executeJavaScript: execute,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  } as unknown as BrowserLiveReloadWebview;
  return {
    fileService,
    fileWatcherService,
    webview,
    executeJavaScript: execute,
    getChangeHandler: () => changeHandler,
    setMtime: (value: number) => {
      mtimeMs = value;
    },
  };
}

beforeEach(() => {
  h.hook.reset();
  lastProps = null;
});

afterEach(() => {
  h.hook.unmount();
});

describe("browser live reload fallback", () => {
  it("uses the native webview reload when present", () => {
    const reload = vi.fn();
    const onReload = vi.fn();
    reloadBrowserLiveReloadPage({ reload }, onReload);
    expect(reload).toHaveBeenCalledTimes(1);
    expect(onReload).not.toHaveBeenCalled();
  });

  it("falls back to platform reload when the placeholder has no native reload", () => {
    const onReload = vi.fn();
    reloadBrowserLiveReloadPage({}, onReload);
    expect(onReload).toHaveBeenCalledTimes(1);
  });

  it("does nothing when the placeholder has no reload and no fallback is provided", () => {
    expect(() => reloadBrowserLiveReloadPage({})).not.toThrow();
  });
});

describe("useBrowserFileLiveReload hook behavior", () => {
  it("uses the latest onReload prop after it changes", async () => {
    const fixture = createFixture();
    const oldOnReload = vi.fn();
    const newOnReload = vi.fn();
    const baseProps: HookProps = {
      currentUrl: CURRENT_URL,
      enabled: true,
      fileService: fixture.fileService,
      fileWatcherService: fixture.fileWatcherService,
      isVisible: false,
      onReload: oldOnReload,
      webview: fixture.webview,
    };

    renderHook(baseProps);
    await settleHook();
    expect(typeof fixture.getChangeHandler()).toBe("function");

    fixture.setMtime(2);
    fixture.getChangeHandler()?.({
      changedPath: MAIN_PATH,
      dirPath: WORK_DIR,
    } as unknown as FileWatchEvent);
    await settleHook();
    expect(oldOnReload).not.toHaveBeenCalled();
    expect(newOnReload).not.toHaveBeenCalled();

    renderHook({ ...baseProps, isVisible: true, onReload: newOnReload });
    await settleHook();
    expect(oldOnReload).not.toHaveBeenCalled();
    expect(newOnReload).toHaveBeenCalledTimes(1);
  });

  it("suppresses a late scroll read after unmount", async () => {
    let resolveScroll!: (value: unknown) => void;
    const pendingScroll = new Promise<unknown>((resolve) => {
      resolveScroll = resolve;
    });
    const fixture = createFixture((code) =>
      code.includes("window.scrollX") ? pendingScroll : Promise.resolve([]),
    );
    const onReload = vi.fn();
    const baseProps: HookProps = {
      currentUrl: CURRENT_URL,
      enabled: true,
      fileService: fixture.fileService,
      fileWatcherService: fixture.fileWatcherService,
      isVisible: false,
      onReload,
      webview: fixture.webview,
    };

    renderHook(baseProps);
    await settleHook();
    expect(typeof fixture.getChangeHandler()).toBe("function");

    fixture.setMtime(2);
    fixture.getChangeHandler()?.({
      changedPath: MAIN_PATH,
      dirPath: WORK_DIR,
    } as unknown as FileWatchEvent);
    await settleHook();

    renderHook({ ...baseProps, isVisible: true });
    expect(fixture.executeJavaScript).toHaveBeenCalledWith(
      expect.stringContaining("window.scrollX"),
    );

    h.hook.unmount();
    resolveScroll({ x: 12, y: 34 });
    await new Promise((resolve) => setTimeout(resolve, 0));
    await Promise.resolve();
    expect(onReload).not.toHaveBeenCalled();
  });
});
