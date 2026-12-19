import { afterEach, describe, expect, it, vi } from "vitest";
import { GEN_UI_FOLLOW_UP_METHOD, GEN_UI_STATE_METHOD } from "@witcode/shared/gen-ui";

const h = vi.hoisted(() => {
  class FakeAppBridge {
    static instances: FakeAppBridge[] = [];
    handlers = new Map<string, (params: any) => Promise<any>>();
    oninitialized?: () => void;
    onerror?: (error: unknown) => void;
    onopenlink?: (params: any) => Promise<any>;
    onsizechange?: (params: any) => void;
    contexts: unknown[] = [];
    closed = false;

    constructor() {
      FakeAppBridge.instances.push(this);
    }

    setRequestHandler(
      method: string,
      _schema: unknown,
      handler: (params: any) => Promise<any>,
    ): void {
      this.handlers.set(method, handler);
    }

    setHostContext(context: unknown): void {
      this.contexts.push(context);
    }

    async connect(_transport: unknown): Promise<void> {}

    async close(): Promise<void> {
      this.closed = true;
    }
  }

  const state = {
    portsHandler: null as null | ((event: any) => void),
    actions: null as null | { sendFollowUp: (params: any) => Promise<void> },
    planeOptions: null as null | { onVisibility?: (visible: boolean) => void },
  };

  return { FakeAppBridge, state };
});

vi.mock("@modelcontextprotocol/ext-apps/app-bridge", () => ({
  AppBridge: h.FakeAppBridge,
}));
vi.mock("@/plugin-ui/hostPrimitives.js", () => ({
  createPluginUiPagePlane: (options: any) => {
    h.state.planeOptions = options;
    return {
      mount: () => {},
      bind: () => () => {},
      preview: () => {},
      focus: () => {},
      captureBounds: () => ({ x: 0, y: 0, width: 10, height: 10 }),
      prepareUnmount: () => {},
      dispose: () => {},
    };
  },
  createPluginUiMessagePortTransport: (port: unknown) => ({ port }),
  getPluginUiSessionActions: () => h.state.actions,
}));
vi.mock("./theme.js", () => ({ readGenUiStyleContext: () => ({}) }));

import { createGenUiPage } from "./page.js";

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function setupPage(options: { setState?: any } = {}) {
  h.FakeAppBridge.instances.length = 0;
  h.state.portsHandler = null;
  h.state.planeOptions = null;
  const sendFollowUp = vi.fn(async (_params: any) => {});
  h.state.actions = { sendFollowUp };
  vi.stubGlobal("document", {
    documentElement: { classList: { contains: () => false } },
  });
  vi.stubGlobal(
    "MutationObserver",
    class {
      observe(): void {}
      disconnect(): void {}
    },
  );
  const setState = options.setState ?? vi.fn(async () => {});
  const page = createGenUiPage({
    target: {
      workspacePath: "D:/workspace",
      workspaceIdentity: "workspace:local",
      sessionId: "session-1",
      path: "card.html",
      instanceKey: "card-1",
    } as any,
    files: {
      readDocument: async () => ({ path: "card.html", html: "<html></html>" }),
    } as any,
    state: {
      setState,
      onStateChanged: () => ({ dispose() {} }),
      prepareSandbox: async () => ({ sandboxId: "sandbox-1", initId: 1 }),
      getState: async () => null,
    } as any,
    platform: {
      onPorts: (callback: (event: any) => void) => {
        h.state.portsHandler = callback;
        return () => {};
      },
      getOwnerWebContentsId: async () => 1,
      consumeUserGesture: async () => true,
    } as any,
    openExternal: vi.fn(),
    confirm: async () => null,
  });
  await flush();
  await flush();
  (h.state as any).planeOptions?.onVisibility?.(true);
  (h.state as any).portsHandler?.({ sandboxId: "sandbox-1", initId: 1, port: {} });
  const bridge = h.FakeAppBridge.instances.at(-1);
  if (!bridge) throw new Error("bridge was not created");
  bridge.oninitialized?.();
  await flush();
  return { page, bridge, setState, sendFollowUp };
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("createGenUiPage save and follow-up handling", () => {
  it("reports a failed save and still allows follow-ups and later saves", async () => {
    const setState = vi
      .fn()
      .mockRejectedValueOnce(new Error("state write failed"))
      .mockResolvedValueOnce(undefined);
    const { bridge, setState: returnedSetState, sendFollowUp } = await setupPage({
      setState,
    });
    expect(returnedSetState).toBe(setState);
    const stateHandler = bridge.handlers.get(GEN_UI_STATE_METHOD);
    const followUpHandler = bridge.handlers.get(GEN_UI_FOLLOW_UP_METHOD);
    expect(stateHandler).toBeDefined();
    expect(followUpHandler).toBeDefined();

    await expect(
      stateHandler!({ state: { modelContent: { n: 1 }, privateContent: null } }),
    ).rejects.toThrow("state write failed");
    expect(setState).toHaveBeenCalledTimes(1);

    await expect(followUpHandler!({ prompt: "continue after failure" })).resolves.toEqual({});
    expect(sendFollowUp).toHaveBeenCalledTimes(1);
    expect(sendFollowUp).toHaveBeenCalledWith({
      prompt: "continue after failure",
      source: { kind: "genUi", path: "card.html", title: undefined },
    });

    await expect(
      stateHandler!({ state: { modelContent: { n: 2 }, privateContent: null } }),
    ).resolves.toEqual({});
    expect(setState).toHaveBeenCalledTimes(2);
  });

  it("allows Tweak submission after a failed save", async () => {
    const setState = vi.fn().mockRejectedValue(new Error("disk full"));
    const { page, bridge, sendFollowUp } = await setupPage({ setState });
    const stateHandler = bridge.handlers.get(GEN_UI_STATE_METHOD)!;

    await expect(
      stateHandler({ state: { modelContent: { n: 1 }, privateContent: null } }),
    ).rejects.toThrow("disk full");
    await expect(page.submitTweaks({})).resolves.toBeUndefined();
    expect(sendFollowUp).toHaveBeenCalledTimes(1);
    expect(sendFollowUp.mock.calls[0]![0].prompt).toContain(
      "Update the Gen UI file card.html",
    );
  });

  it("waits for an in-flight failed save before sending a follow-up without inheriting its rejection", async () => {
    let rejectSave!: (error: Error) => void;
    const setState = vi.fn(
      () =>
        new Promise<void>((_resolve, reject) => {
          rejectSave = reject;
        }),
    );
    const { bridge, sendFollowUp } = await setupPage({ setState });
    const stateHandler = bridge.handlers.get(GEN_UI_STATE_METHOD)!;
    const followUpHandler = bridge.handlers.get(GEN_UI_FOLLOW_UP_METHOD)!;

    const save = stateHandler({ state: { modelContent: 1, privateContent: null } });
    await flush();
    expect(setState).toHaveBeenCalledTimes(1);
    const followUp = followUpHandler({ prompt: "after pending save" });
    await flush();
    expect(sendFollowUp).not.toHaveBeenCalled();

    rejectSave(new Error("save failed later"));
    await expect(save).rejects.toThrow("save failed later");
    await flush();
    expect(sendFollowUp).toHaveBeenCalledTimes(1);
    expect(sendFollowUp.mock.calls[0]![0].prompt).toBe("after pending save");
    await expect(followUp).resolves.toEqual({});
  });
});
