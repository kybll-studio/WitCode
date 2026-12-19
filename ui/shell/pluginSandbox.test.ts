import { describe, expect, it, vi } from "vitest";
import {
  PluginSandboxHost,
  parseSandboxRegisterInput,
} from "./pluginSandbox.js";
import type { HubPeerClient } from "./hubPeer.js";
import type { PluginSandboxPortsEvent } from "@witcode/shared/mcp-apps";

type HubListener = (event: { payload: unknown }) => void;

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function waitFor(condition: () => boolean, timeoutMs = 1_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error("timed out waiting for condition");
    await new Promise<void>((resolve) => setTimeout(resolve, 2));
  }
}

const INSTANCE = {
  runtimeId: "runtime-1",
  generation: 1,
  appIdentity: "a".repeat(64),
  token: "token-1",
};

function registerParams(overrides: Record<string, unknown> = {}) {
  return {
    instance: INSTANCE,
    ownerWebContentsId: 42,
    scopeId: "tool:call-1",
    html: "<!doctype html><title>plugin</title>",
    sessionId: "session-1",
    pluginId: "plugin-1",
    serverName: "server-1",
    permissions: ["clipboardWrite", "camera"],
    prefersBorder: true,
    heightHint: 320,
    ...overrides,
  };
}

function createRig() {
  const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const listeners = new Map<string, Set<HubListener>>();
  const state = {
    ownerId: 42 as number,
    failConnect: false,
    registerInitId: 9,
    registerCalls: 0,
    releaseCalls: 0,
  };
  const invoke = async (
    command: string,
    args?: Record<string, unknown>,
  ): Promise<unknown> => {
    calls.push({ command, args });
    if (command === "witcode_hub_peer_connect") {
      if (state.failConnect) throw new Error("host rejected connect");
      return {
        role: String(args?.role),
        connected: true,
        ownerLabel: "main",
        generation: 1,
        pendingCount: 0,
        listenerCount: 1,
      };
    }
    if (command === "witcode_hub_peer_disconnect") {
      return {
        role: String(args?.role),
        connected: false,
        ownerLabel: null,
        generation: 2,
        pendingCount: 0,
        listenerCount: 0,
      };
    }
    if (command === "witcode_hub_peer_respond") return true;
    if (command === "witcode_sandbox_owner") return state.ownerId;
    if (command === "witcode_sandbox_register_content") {
      state.registerCalls += 1;
      const sandboxId = String(args?.sandboxId);
      const initId = state.registerInitId;
      return {
        sandboxId,
        initId,
        shellUrl: `witcode-sandbox://localhost/sandbox/${sandboxId}/shell?init=${initId}`,
      };
    }
    if (command === "witcode_sandbox_release_content") {
      state.releaseCalls += 1;
      return true;
    }
    throw new Error(`unexpected command: ${command}`);
  };
  const listen = async <T,>(
    event: string,
    handler: (event: { payload: T }) => void,
  ): Promise<() => void> => {
    if (!listeners.has(event)) listeners.set(event, new Set());
    const listener = handler as HubListener;
    listeners.get(event)!.add(listener);
    return () => {
      listeners.get(event)?.delete(listener);
    };
  };
  const emit = (event: string, payload: unknown): void => {
    for (const listener of [...(listeners.get(event) ?? [])]) listener({ payload });
  };
  return { calls, listeners, state, invoke, listen, emit };
}

function createPort() {
  return {
    postMessage: vi.fn(),
    onmessage: null,
    close: vi.fn(),
  };
}

async function request(
  rig: ReturnType<typeof createRig>,
  requestId: number,
  method: string,
  params: unknown,
): Promise<Record<string, unknown>> {
  rig.emit("witcode://plugin-ui-request", { requestId, method, params });
  await waitFor(() =>
    rig.calls.some(
      (call) =>
        call.command === "witcode_hub_peer_respond" && call.args?.requestId === requestId,
    ),
  );
  const call = rig.calls.find(
    (entry) =>
      entry.command === "witcode_hub_peer_respond" && entry.args?.requestId === requestId,
  )!;
  return call.args as Record<string, unknown>;
}

describe("parseSandboxRegisterInput", () => {
  it("normalizes permissions and validates registration fields", () => {
    const parsed = parseSandboxRegisterInput(registerParams());
    expect(parsed.permissions).toEqual(["camera", "clipboardWrite"]);
    expect(parsed.ownerWebContentsId).toBe(42);
    expect(() =>
      parseSandboxRegisterInput(registerParams({ permissions: ["serial"] })),
    ).toThrow(/unsupported sandbox permission/);
    expect(() =>
      parseSandboxRegisterInput(registerParams({ ownerWebContentsId: 0 })),
    ).toThrow(/ownerWebContentsId/);
    expect(() =>
      parseSandboxRegisterInput(
        registerParams({ instance: { ...INSTANCE, appIdentity: "A".repeat(64) } }),
      ),
    ).toThrow(/appIdentity/);
    expect(() =>
      parseSandboxRegisterInput(
        registerParams({ csp: { connectDomains: ["https://a.example; script-src *"] } }),
      ),
    ).toThrow(/invalid domain/);
    expect(() =>
      parseSandboxRegisterInput(registerParams({ csp: { defaultSrc: ["x"] } })),
    ).toThrow(/not supported/);
    expect(() =>
      parseSandboxRegisterInput(registerParams({ contentKind: "other" })),
    ).toThrow(/contentKind/);
  });
});

describe("PluginSandboxHost", () => {
  it("registers a sandbox, forwards its port, and recycles the instance", async () => {
    const rig = createRig();
    let now = 1_000;
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      createSandboxId: () => "sandbox-test",
      now: () => now,
    });
    const lister = vi.fn(async () => ({ surfaces: [{ id: "surface-1" }] }));
    await host.start({ listSurfaces: lister });
    await expect(host.getOwnerWebContentsId()).resolves.toBe(42);

    const response = await request(rig, 1, "registerSandbox", registerParams());
    expect(response.outcome).toMatchObject({
      kind: "result",
      result: {
        sandboxId: "sandbox-test",
        initId: 9,
        shellUrl: "witcode-sandbox://localhost/sandbox/sandbox-test/shell?init=9",
        partition: "persist:witcode-plugin-server-1-1",
        resourceMeta: {
          permissions: ["camera", "clipboardWrite"],
          prefersBorder: true,
          heightHint: 320,
        },
      },
    });
    expect(rig.state.registerCalls).toBe(1);
    const registerCall = rig.calls.find(
      (call) => call.command === "witcode_sandbox_register_content",
    );
    expect(registerCall?.args).toMatchObject({
      sandboxId: "sandbox-test",
      html: "<!doctype html><title>plugin</title>",
      permissions: ["camera", "clipboardWrite"],
    });
    expect(host.resolveSandboxFrame(
      "witcode-sandbox://localhost/sandbox/sandbox-test/shell?init=9",
    )).toEqual({
      sandboxId: "sandbox-test",
      initId: 9,
      shellUrl: "witcode-sandbox://localhost/sandbox/sandbox-test/shell?init=9",
      allow: "camera; clipboard-write",
    });
    expect(host.resolveSandboxFrame("witcode-sandbox://localhost/nope")).toBeNull();

    // 端口在没有订阅者时排队，首次订阅后补发。
    const firstPort = createPort();
    host.deliverSandboxPort({ sandboxId: "sandbox-test", initId: 9, port: firstPort });
    const received: PluginSandboxPortsEvent[] = [];
    const off = host.onPorts((event) => received.push(event));
    expect(received.map((event) => event.port)).toEqual([firstPort]);
    const secondPort = createPort();
    host.deliverSandboxPort({ sandboxId: "sandbox-test", initId: 9, port: secondPort });
    expect(received.map((event) => event.port)).toEqual([firstPort, secondPort]);
    const stalePort = createPort();
    host.deliverSandboxPort({ sandboxId: "sandbox-test", initId: 8, port: stalePort });
    expect(stalePort.close).toHaveBeenCalled();
    off();

    expect(await host.consumeUserGesture("sandbox-test")).toBe(false);
    host.noteSandboxInteraction("sandbox-test");
    expect(await host.consumeUserGesture("sandbox-test")).toBe(true);
    expect(await host.consumeUserGesture("sandbox-test")).toBe(false);
    host.noteSandboxInteraction("sandbox-test");
    now += 10_001;
    expect(await host.consumeUserGesture("sandbox-test")).toBe(false);

    const listResponse = await request(rig, 2, "listSurfaces", {
      workspacePath: "C:/workspace",
    });
    expect(listResponse.outcome).toEqual({
      kind: "result",
      result: [{ id: "surface-1" }],
    });
    expect(lister).toHaveBeenCalledWith({ workspacePath: "C:/workspace" });

    const recycleResponse = await request(rig, 3, "recycleInstance", {
      workspacePath: "C:/workspace",
      instance: INSTANCE,
      sessionId: "session-1",
      pluginId: "plugin-1",
      serverName: "server-1",
    });
    expect(recycleResponse.outcome).toEqual({ kind: "result", result: true });
    const releaseCall = rig.calls.find(
      (call) => call.command === "witcode_sandbox_release_content",
    );
    expect(releaseCall?.args).toEqual({ sandboxId: "sandbox-test", initId: 9 });
    const portAfterRecycle = createPort();
    host.deliverSandboxPort({
      sandboxId: "sandbox-test",
      initId: 9,
      port: portAfterRecycle,
    });
    expect(portAfterRecycle.close).toHaveBeenCalled();

    await host.dispose();
    expect(
      rig.calls.some(
        (call) =>
          call.command === "witcode_hub_peer_disconnect" && call.args?.role === "plugin-ui",
      ),
    ).toBe(true);
    expect(rig.listeners.get("witcode://plugin-ui-request")?.size ?? 0).toBe(0);
  });

  it("fails closed for tool execution, owner mismatches and unknown methods", async () => {
    const rig = createRig();
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      createSandboxId: () => "sandbox-test",
    });
    await host.start();
    await host.getOwnerWebContentsId();
    const mismatch = await request(
      rig,
      1,
      "registerSandbox",
      registerParams({ ownerWebContentsId: 7 }),
    );
    expect(mismatch.outcome).toMatchObject({
      kind: "error",
      code: "invalid_request",
    });
    expect(rig.state.registerCalls).toBe(0);

    const callTool = await request(rig, 2, "callTool", { callId: "c1" });
    expect(callTool.outcome).toMatchObject({ kind: "error", code: "unavailable" });
    expect(String((callTool.outcome as { message?: string }).message)).toContain(
      "hub_peer",
    );
    expect(String((callTool.outcome as { message?: string }).message)).not.toContain(
      "approval",
    );
    const subscribe = await request(rig, 3, "subscribeResource", { uri: "ui://x/y" });
    expect(subscribe.outcome).toMatchObject({ kind: "error", code: "unavailable" });
    expect(String((subscribe.outcome as { message?: string }).message)).toContain(
      "hub_peer",
    );
    const unsubscribe = await request(rig, 4, "unsubscribeResource", {
      uri: "ui://x/y",
    });
    expect(unsubscribe.outcome).toMatchObject({ kind: "error", code: "unavailable" });
    expect(String((unsubscribe.outcome as { message?: string }).message)).toContain(
      "hub_peer",
    );
    const unknown = await request(rig, 5, "unknownMethod", {});
    expect(unknown.outcome).toMatchObject({ kind: "error", code: "unavailable" });

    const unbound = await request(rig, 6, "listSurfaces", {
      workspacePath: "C:/workspace",
    });
    expect(unbound.outcome).toMatchObject({ kind: "error", code: "unavailable" });
    await host.dispose();
  });

  it("releases registered documents on dispose and ignores stale init ids", async () => {
    const rig = createRig();
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      createSandboxId: () => "sandbox-test",
    });
    await host.start();
    await request(rig, 1, "registerSandbox", registerParams());
    await host.disposeSandbox("sandbox-test", 8);
    expect(rig.state.releaseCalls).toBe(0);
    await host.disposeSandbox("sandbox-test", 9);
    expect(rig.state.releaseCalls).toBe(1);
    // Gen UI / extension views use the `sandbox.register` alias.
    await request(rig, 2, "sandbox.register", registerParams());
    await host.dispose();
    expect(rig.state.releaseCalls).toBe(2);
    await expect(host.start()).rejects.toThrow(/disposed/);
  });

  it("injects the Gen UI runtime before registering the sandbox", async () => {
    const rig = createRig();
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      createSandboxId: () => "sandbox-test",
    });
    await host.start();
    await host.getOwnerWebContentsId();
    const template =
      '<!doctype html><html><head><meta charset="utf-8">' +
      "<!--__WITCODE_GEN_UI_STYLES__-->" +
      '<script type="application/json" id="witcode-gen-ui-initial-state">null</script>' +
      '<script src="__WITCODE_GEN_UI_RUNTIME__"></script>' +
      '</head><body><div class="card">hello</div><!--__WITCODE_GEN_UI_INNER_KIT__--></body></html>';
    const response = await request(rig, 1, "sandbox.register", {
      ...registerParams({
        contentKind: "gen-ui",
        sessionId: "session-1",
        pluginId: undefined,
        serverName: undefined,
        permissions: [],
        html: template,
      }),
    });
    expect(response.outcome).toMatchObject({
      kind: "result",
      result: { sandboxId: "sandbox-test", initId: 9 },
    });
    const result = (response.outcome as { result: Record<string, unknown> }).result;
    expect(result).toMatchObject({
      sandboxId: "sandbox-test",
      initId: 9,
      shellUrl: "witcode-sandbox://localhost/sandbox/sandbox-test/shell?init=9",
      partition: "persist:witcode-plugin-runtime-1-1",
    });
    expect(rig.state.registerCalls).toBe(1);
    const registerCall = rig.calls.find(
      (call) => call.command === "witcode_sandbox_register_content",
    );
    const html = String((registerCall?.args as { html?: unknown } | undefined)?.html ?? "");
    expect(html).not.toContain("__WITCODE_GEN_UI_RUNTIME__");
    expect(html).not.toContain("<!--__WITCODE_GEN_UI_STYLES__-->");
    expect(html).not.toContain("<!--__WITCODE_GEN_UI_INNER_KIT__-->");
    expect(html).not.toContain('src="__WITCODE_GEN_UI_RUNTIME__"');
    expect(html).toContain("__witcodeGenUiRuntime");
    expect(html).toContain("--gen-ui-card");
    expect(html).toContain('id="witcode-gen-ui-document-scrollbar"');
    expect(html).toContain('id="witcode-visualization-tabs"');
    expect(html).toContain('id="witcode-gen-ui-initial-state">null</script>');
    expect(html).toContain('<div class="card">hello</div>');
    expect(registerCall?.args).toMatchObject({ sandboxId: "sandbox-test", html });
    expect(registerCall?.args).not.toHaveProperty("permissions");
    await host.dispose();
  });

  it("fails closed when Gen UI placeholders are malformed and never registers the document", async () => {
    const rig = createRig();
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      createSandboxId: () => "sandbox-test",
    });
    await host.start();
    await host.getOwnerWebContentsId();
    const response = await request(rig, 1, "sandbox.register", {
      ...registerParams({
        contentKind: "gen-ui",
        sessionId: "session-1",
        pluginId: undefined,
        serverName: undefined,
        html: '<!doctype html><html><head>__WITCODE_GEN_UI_RUNTIME__</head><body></body></html>',
      }),
    });
    expect(response.outcome).toMatchObject({
      kind: "error",
      code: "unavailable",
    });
    expect(String((response.outcome as { message?: string }).message ?? "")).toContain(
      "Gen UI sandbox runtime injection failed",
    );
    expect(rig.state.registerCalls).toBe(0);
    await host.dispose();
  });

  it("does not inject Gen UI placeholders into non-Gen-UI content", async () => {
    const rig = createRig();
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      createSandboxId: () => "sandbox-test",
    });
    await host.start();
    await host.getOwnerWebContentsId();
    const html = '<!doctype html><html><head>__WITCODE_GEN_UI_RUNTIME__</head><body></body></html>';
    const response = await request(rig, 1, "sandbox.register", {
      ...registerParams({ contentKind: "extension", html }),
    });
    expect(response.outcome).toMatchObject({ kind: "result" });
    expect(rig.state.registerCalls).toBe(1);
    const registerCall = rig.calls.find(
      (call) => call.command === "witcode_sandbox_register_content",
    );
    expect(registerCall?.args).toMatchObject({ html });
    await host.dispose();
  });

  it("cleans listeners when the plugin-ui peer cannot connect", async () => {
    const rig = createRig();
    rig.state.failConnect = true;
    const host = new PluginSandboxHost({ invoke: rig.invoke, listen: rig.listen });
    await expect(host.start()).rejects.toThrow(/failed to connect the plugin-ui hub peer/);
    expect(rig.listeners.get("witcode://plugin-ui-request")?.size ?? 0).toBe(0);
    expect(rig.listeners.get("witcode://plugin-ui-notification")?.size ?? 0).toBe(0);
    await flush();
  });

  it("propagates sandbox release failures on dispose while still disconnecting", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const rig = createRig();
      const invoke: typeof rig.invoke = async (command, args) => {
        if (command === "witcode_sandbox_release_content") {
          rig.calls.push({ command, args });
          throw new Error("release failed");
        }
        return rig.invoke(command, args);
      };
      const host = new PluginSandboxHost({
        invoke,
        listen: rig.listen,
        createSandboxId: () => "sandbox-test",
      });
      await host.start();
      await host.getOwnerWebContentsId();
      await request(rig, 1, "registerSandbox", registerParams());
      await expect(host.dispose()).rejects.toThrow(/release failed/);
      expect(
        rig.calls.some(
          (call) =>
            call.command === "witcode_hub_peer_disconnect" && call.args?.role === "plugin-ui",
        ),
      ).toBe(true);
      expect(rig.listeners.get("witcode://plugin-ui-request")?.size ?? 0).toBe(0);
      expect(rig.listeners.get("witcode://plugin-ui-notification")?.size ?? 0).toBe(0);
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("clears a shared rejected start promise so the next start reconnects", async () => {
    const rig = createRig();
    let rejectFirst: ((error: Error) => void) | undefined;
    let connected = false;
    const makeStatus = () => ({
      role: "plugin-ui" as const,
      connected,
      ownerLabel: connected ? "main" : null,
      generation: connected ? 2 : 0,
      pendingCount: 0,
      listenerCount: connected ? 2 : 0,
    });
    const connect = vi
      .fn()
      .mockImplementationOnce(
        () =>
          new Promise<ReturnType<typeof makeStatus>>((_resolve, reject) => {
            rejectFirst = reject;
          }),
      )
      .mockImplementationOnce(async () => {
        connected = true;
        return makeStatus();
      });
    const fakePeer = {
      get connected() {
        return connected;
      },
      get status() {
        return connected ? makeStatus() : null;
      },
      connect,
      addConnectionLostListener: vi.fn(() => () => {}),
      dispose: vi.fn(async () => {
        connected = false;
      }),
    };
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      peerClient: fakePeer as unknown as HubPeerClient,
    });

    const first = host.start();
    const second = host.start();
    expect(connect).toHaveBeenCalledTimes(1);
    rejectFirst?.(new Error("connect failed"));
    const results = await Promise.allSettled([first, second]);
    expect(results.map((result) => result.status)).toEqual(["rejected", "rejected"]);
    expect(host.peerStatus).toBeNull();

    const retry = host.start();
    expect(connect).toHaveBeenCalledTimes(2);
    await expect(retry).resolves.toMatchObject({ connected: true });
    expect(host.peerStatus?.connected).toBe(true);
    await host.dispose();
  });

  it("forwards connection loss and rebuilds the plugin-ui peer on the next start", async () => {
    const rig = createRig();
    type LostListener = (failure: { role: "plugin-ui"; error: Error }) => void;
    const connectionLostListeners = new Set<LostListener>();
    let connected = false;
    let generation = 0;
    let resolveConnect: (() => void) | undefined;
    const fireConnect = () => resolveConnect?.();
    const makeStatus = () => ({
      role: "plugin-ui" as const,
      connected,
      ownerLabel: connected ? "main" : null,
      generation,
      pendingCount: 0,
      listenerCount: connected ? 2 : 0,
    });
    const connect = vi.fn(
      () =>
        new Promise<ReturnType<typeof makeStatus>>((resolve) => {
          generation += 1;
          resolveConnect = () => {
            connected = true;
            resolve(makeStatus());
          };
        }),
    );
    const fakePeer = {
      get connected() {
        return connected;
      },
      get status() {
        return connected ? makeStatus() : null;
      },
      connect,
      addConnectionLostListener(listener: LostListener) {
        connectionLostListeners.add(listener);
        return () => {
          connectionLostListeners.delete(listener);
        };
      },
      dispose: vi.fn(async () => {
        connected = false;
      }),
    };
    const onConnectionLost = vi.fn();
    const host = new PluginSandboxHost({
      invoke: rig.invoke,
      listen: rig.listen,
      peerClient: fakePeer as unknown as HubPeerClient,
      onConnectionLost,
    });

    const firstStart = host.start();
    const concurrentStart = host.start();
    expect(connect).toHaveBeenCalledTimes(1);
    fireConnect();
    await Promise.all([firstStart, concurrentStart]);
    expect(host.peerStatus?.connected).toBe(true);
    await host.start();
    expect(connect).toHaveBeenCalledTimes(1);

    // A dropped connection clears HubPeerClient state before notifying listeners.
    connected = false;
    for (const listener of [...connectionLostListeners]) {
      listener({ role: "plugin-ui", error: new Error("reassert rejected") });
    }
    expect(onConnectionLost).toHaveBeenCalledTimes(1);
    expect(onConnectionLost.mock.calls[0]?.[0]).toMatchObject({ role: "plugin-ui" });
    expect(host.peerStatus).toBeNull();

    resolveConnect = undefined;
    const reconnectA = host.start();
    const reconnectB = host.start();
    expect(connect).toHaveBeenCalledTimes(2);
    fireConnect();
    await Promise.all([reconnectA, reconnectB]);
    expect(host.peerStatus?.connected).toBe(true);

    const staleListeners = [...connectionLostListeners];
    await host.dispose();
    expect(connectionLostListeners.size).toBe(0);
    for (const listener of staleListeners) {
      listener({ role: "plugin-ui", error: new Error("late loss") });
    }
    expect(onConnectionLost).toHaveBeenCalledTimes(1);
  });
});
