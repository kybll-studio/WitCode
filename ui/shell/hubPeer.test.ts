import { describe, expect, it, vi } from "vitest";
import {
  HUB_PEER_EVENTS,
  HubPeerClient,
  HubPeerError,
  parseHubPeerNotificationPayload,
  parseHubPeerRequestPayload,
  parseHubPeerStatus,
  unsupportedHubMethod,
} from "./hubPeer.js";

type HubListener = (event: { payload: unknown }) => void;

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function createRig() {
  const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const order: string[] = [];
  const listeners = new Map<string, Set<HubListener>>();
  const state = {
    failConnect: false,
    connect: async (role: string) => ({
      role,
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    }),
  };
  const invoke = async (
    command: string,
    args?: Record<string, unknown>,
  ): Promise<unknown> => {
    order.push(`invoke:${command}`);
    calls.push({ command, args });
    if (command === "witcode_hub_peer_connect") {
      if (state.failConnect) throw new Error("host rejected connect");
      return state.connect(String(args?.role));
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
    if (command === "witcode_hub_peer_status") {
      return {
        role: String(args?.role),
        connected: true,
        ownerLabel: "main",
        generation: 1,
        pendingCount: 0,
        listenerCount: 1,
      };
    }
    throw new Error(`unexpected command: ${command}`);
  };
  const listen = async <T,>(
    event: string,
    handler: (event: { payload: T }) => void,
  ): Promise<() => void> => {
    order.push(`listen:${event}`);
    if (!listeners.has(event)) listeners.set(event, new Set());
    const listener = handler as HubListener;
    listeners.get(event)!.add(listener);
    return () => {
      listeners.get(event)?.delete(listener);
    };
  };
  const emit = (event: string, payload: unknown): void => {
    for (const listener of [...(listeners.get(event) ?? [])]) {
      listener({ payload });
    }
  };
  return { calls, order, listeners, state, invoke, listen, emit };
}

function respondCalls(rig: ReturnType<typeof createRig>) {
  return rig.calls.filter((call) => call.command === "witcode_hub_peer_respond");
}

describe("hubPeer payload validation", () => {
  it("accepts well-formed request/notification/status payloads", () => {
    expect(parseHubPeerRequestPayload({ requestId: 0, method: "m", params: { a: 1 } })).toEqual({
      requestId: 0,
      method: "m",
      params: { a: 1 },
    });
    expect(parseHubPeerRequestPayload({ requestId: -1, method: "m" })).toBeNull();
    expect(parseHubPeerRequestPayload({ requestId: 1.5, method: "m" })).toBeNull();
    expect(parseHubPeerRequestPayload({ requestId: 1, method: "" })).toBeNull();
    expect(parseHubPeerRequestPayload(null)).toBeNull();
    expect(parseHubPeerNotificationPayload({ method: "n" })).toEqual({
      method: "n",
      params: undefined,
    });
    expect(parseHubPeerNotificationPayload({ method: 3 })).toBeNull();
    expect(
      parseHubPeerStatus(
        {
          role: "plugin-ui",
          connected: true,
          ownerLabel: "main",
          generation: 1,
          pendingCount: 0,
          listenerCount: 1,
        },
        "plugin-ui",
      ),
    ).toMatchObject({ connected: true });
    expect(
      parseHubPeerStatus(
        {
          role: "session-agent",
          connected: true,
          ownerLabel: null,
          generation: 1,
          pendingCount: 0,
          listenerCount: 1,
        },
        "plugin-ui",
      ),
    ).toBeNull();
    expect(parseHubPeerStatus({ role: "plugin-ui", connected: "yes" }, "plugin-ui")).toBeNull();
  });

  it("reports unsupported methods as explicit unavailable errors", () => {
    const error = unsupportedHubMethod("plugin-ui", "nope");
    expect(error).toBeInstanceOf(HubPeerError);
    expect(error.code).toBe("unavailable");
    expect(error.message).toContain("nope");
  });
});

describe("HubPeerClient", () => {
  it("registers both listeners before invoking connect", async () => {
    const rig = createRig();
    const client = new HubPeerClient("plugin-ui", rig);
    const status = await client.connect({ request: () => null });
    expect(status).toMatchObject({ role: "plugin-ui", connected: true });
    const events = HUB_PEER_EVENTS["plugin-ui"];
    const connectIndex = rig.order.indexOf("invoke:witcode_hub_peer_connect");
    expect(rig.order.indexOf(`listen:${events.request}`)).toBeLessThan(connectIndex);
    expect(rig.order.indexOf(`listen:${events.notification}`)).toBeLessThan(connectIndex);
    expect(rig.listeners.get(events.request)?.size).toBe(1);
    expect(client.connected).toBe(true);
    await client.dispose();
  });

  it("answers a request exactly once and ignores duplicate ids", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const rig = createRig();
      const client = new HubPeerClient("plugin-ui", rig);
      const gate = deferred<unknown>();
      const handler = vi.fn(() => gate.promise);
      await client.connect({ request: handler });
      const requestPayload = { requestId: 4, method: "registerSandbox", params: { a: 1 } };
      rig.emit(HUB_PEER_EVENTS["plugin-ui"].request, requestPayload);
      rig.emit(HUB_PEER_EVENTS["plugin-ui"].request, requestPayload);
      expect(handler).toHaveBeenCalledTimes(1);
      gate.resolve({ ok: true });
      await flush();
      expect(respondCalls(rig)).toHaveLength(1);
      expect(respondCalls(rig)[0]?.args).toEqual({
        role: "plugin-ui",
        requestId: 4,
        outcome: { kind: "result", result: { ok: true } },
      });
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("ignored duplicate plugin-ui hub request 4"),
      );
      await client.dispose();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("returns structured errors and treats undefined results as null", async () => {
    const rig = createRig();
    const client = new HubPeerClient("plugin-ui", rig);
    let next: "undefined" | "structured" | "generic" = "undefined";
    await client.connect({
      request: () => {
        if (next === "undefined") return undefined;
        if (next === "structured") throw new HubPeerError("invalid_request", "bad params");
        throw new Error("boom");
      },
    });
    const request = HUB_PEER_EVENTS["plugin-ui"].request;
    rig.emit(request, { requestId: 1, method: "listSurfaces", params: {} });
    await flush();
    next = "structured";
    rig.emit(request, { requestId: 2, method: "callTool", params: {} });
    await flush();
    next = "generic";
    rig.emit(request, { requestId: 3, method: "callTool", params: {} });
    await flush();
    expect(respondCalls(rig).map((call) => call.args?.outcome)).toEqual([
      { kind: "result", result: null },
      { kind: "error", code: "invalid_request", message: "bad params" },
      { kind: "error", code: "failed", message: "boom" },
    ]);
    await client.dispose();
  });

  it("ignores malformed events and late events after disconnect", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const rig = createRig();
      const client = new HubPeerClient("plugin-ui", rig);
      const handler = vi.fn(() => null);
      await client.connect({ request: handler });
      rig.emit(HUB_PEER_EVENTS["plugin-ui"].request, null);
      rig.emit(HUB_PEER_EVENTS["plugin-ui"].request, { requestId: -2, method: "x" });
      expect(handler).not.toHaveBeenCalled();
      await client.disconnect();
      expect(rig.listeners.get(HUB_PEER_EVENTS["plugin-ui"].request)?.size ?? 0).toBe(0);
      rig.emit(HUB_PEER_EVENTS["plugin-ui"].request, { requestId: 1, method: "x" });
      await flush();
      expect(handler).not.toHaveBeenCalled();
      expect(respondCalls(rig)).toHaveLength(0);
      expect(errorSpy).toHaveBeenCalled();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("cleans up listeners when connect fails", async () => {
    const rig = createRig();
    rig.state.failConnect = true;
    const client = new HubPeerClient("session-agent", rig);
    await expect(client.connect({ request: () => null })).rejects.toThrow(
      /failed to connect the session-agent hub peer: host rejected connect/,
    );
    const events = HUB_PEER_EVENTS["session-agent"];
    expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
    expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
    expect(client.status).toBeNull();
    // The Rust connect command itself rejected, so no disconnect is necessary.
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(0);
  });

  it("best-effort disconnects when connect returns an invalid status", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const rig = createRig();
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_connect") {
          rig.calls.push({ command, args });
          return { role: "plugin-ui", connected: "yes" };
        }
        if (command === "witcode_hub_peer_disconnect") {
          rig.calls.push({ command, args });
          throw new Error("disconnect cleanup failed");
        }
        return rig.invoke(command, args);
      };
      const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
      await expect(client.connect({ request: () => null })).rejects.toThrow(
        /failed to connect the plugin-ui hub peer: witcode_hub_peer_connect returned an invalid status for plugin-ui/,
      );
      const disconnectCalls = rig.calls.filter(
        (call) => call.command === "witcode_hub_peer_disconnect",
      );
      expect(disconnectCalls).toEqual([{ command: "witcode_hub_peer_disconnect", args: { role: "plugin-ui" } }]);
      expect(warnSpy).toHaveBeenCalledWith(
        expect.stringContaining("failed to disconnect plugin-ui hub peer after connect failure"),
        expect.any(Error),
      );
      const events = HUB_PEER_EVENTS["plugin-ui"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
      expect(client.status).toBeNull();
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("disconnects the Rust peer when disposed while connect is in flight", async () => {
    const rig = createRig();
    const connectGate = deferred<unknown>();
    let connectCalls = 0;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        connectCalls += 1;
        rig.calls.push({ command, args });
        return connectGate.promise;
      }
      return rig.invoke(command, args);
    };
    const client = new HubPeerClient("session-agent", { invoke, listen: rig.listen });
    const connecting = client.connect({ request: () => null });
    await flush();
    expect(connectCalls).toBe(1);
    await client.dispose();
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect").length,
    ).toBeGreaterThanOrEqual(1);
    connectGate.resolve({
      role: "session-agent",
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    });
    await expect(connecting).rejects.toThrow(
      /failed to connect the session-agent hub peer: session-agent hub peer connection was cancelled/,
    );
    const events = HUB_PEER_EVENTS["session-agent"];
    expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
    expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
    expect(client.status).toBeNull();
    const disconnects = rig.calls.filter(
      (call) => call.command === "witcode_hub_peer_disconnect",
    );
    expect(disconnects.length).toBeGreaterThanOrEqual(2);
    expect(disconnects.every((call) => call.args?.role === "session-agent")).toBe(true);
  });

  it("does not disconnect a newer connection when a superseded connect resolves late", async () => {
    const rig = createRig();
    const firstConnect = deferred<unknown>();
    let connectCalls = 0;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        const index = connectCalls;
        connectCalls += 1;
        rig.calls.push({ command, args });
        if (index === 0) return firstConnect.promise;
        return {
          role: String(args?.role),
          connected: true,
          ownerLabel: "main",
          generation: 1,
          pendingCount: 0,
          listenerCount: 1,
        };
      }
      return rig.invoke(command, args);
    };
    const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
    const first = client.connect({ request: () => null });
    await flush();
    const second = client.connect({ request: () => null });
    await expect(second).resolves.toMatchObject({ role: "plugin-ui", connected: true });
    firstConnect.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    });
    await expect(first).rejects.toThrow(/connection was cancelled/);
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(0);
    const events = HUB_PEER_EVENTS["plugin-ui"];
    expect(rig.listeners.get(events.request)?.size ?? 0).toBe(1);
    expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(1);
    expect(client.connected).toBe(true);
    await client.dispose();
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(1);
  });

  it("logs disconnect failures, releases listeners and allows reconnect", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const rig = createRig();
      let failDisconnect = true;
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_disconnect" && failDisconnect) {
          rig.calls.push({ command, args });
          throw new Error("disconnect failed");
        }
        return rig.invoke(command, args);
      };
      const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
      await client.connect({ request: () => null });
      await expect(client.disconnect()).rejects.toThrow(
        /failed to disconnect the plugin-ui hub peer: disconnect failed/,
      );
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("failed to disconnect the plugin-ui hub peer: disconnect failed"),
        expect.any(Error),
      );
      const events = HUB_PEER_EVENTS["plugin-ui"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
      expect(client.connected).toBe(false);

      failDisconnect = false;
      await expect(client.connect({ request: () => null })).resolves.toMatchObject({
        role: "plugin-ui",
        connected: true,
      });
      await client.dispose();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("replaces an existing connection on reconnect", async () => {
    const rig = createRig();
    const client = new HubPeerClient("session-agent", rig);
    await client.connect({ request: () => null });
    await client.connect({ request: () => null });
    const disconnects = rig.calls.filter(
      (call) => call.command === "witcode_hub_peer_disconnect",
    );
    expect(disconnects).toHaveLength(1);
    expect(rig.listeners.get(HUB_PEER_EVENTS["session-agent"].request)?.size).toBe(1);
    await client.dispose();
  });

  it("cleans up the Rust peer when connect resolves after an interleaved disconnect", async () => {
    const rig = createRig();
    const connectGate = deferred<unknown>();
    let connectCalls = 0;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        connectCalls += 1;
        rig.calls.push({ command, args });
        return connectGate.promise;
      }
      return rig.invoke(command, args);
    };
    const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
    const connecting = client.connect({ request: () => null });
    await flush();
    expect(connectCalls).toBe(1);
    await client.disconnect();

    connectGate.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    });
    await expect(connecting).rejects.toThrow(/connection was cancelled/);
    const disconnects = rig.calls.filter(
      (call) => call.command === "witcode_hub_peer_disconnect",
    );
    // One disconnect from the interleaved call, one cleanup after the late Rust connect.
    expect(disconnects).toHaveLength(2);
    expect(client.status).toBeNull();
    const events = HUB_PEER_EVENTS["plugin-ui"];
    expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
    expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
  });

  it("cleans up a stale Rust connect when the newer connect fails during listen", async () => {
    const rig = createRig();
    const firstConnect = deferred<unknown>();
    let connectCalls = 0;
    let listenCalls = 0;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        connectCalls += 1;
        rig.calls.push({ command, args });
        return firstConnect.promise;
      }
      return rig.invoke(command, args);
    };
    const listen: typeof rig.listen = async (event, handler) => {
      listenCalls += 1;
      if (listenCalls === 3) throw new Error("second listen failed");
      return rig.listen(event, handler);
    };
    const client = new HubPeerClient("plugin-ui", { invoke, listen });
    const first = client.connect({ request: () => null });
    const firstResult = first.then(
      () => null,
      (error: unknown) => error,
    );
    await flush();
    expect(connectCalls).toBe(1);

    const second = client.connect({ request: () => null });
    await expect(second).rejects.toThrow(/second listen failed/);

    firstConnect.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    });
    const firstError = await firstResult;
    expect(firstError).toBeInstanceOf(Error);
    expect(String(firstError)).toContain("connection was cancelled");
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(1);
    expect(client.status).toBeNull();
    const events = HUB_PEER_EVENTS["plugin-ui"];
    expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
    expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
  });

  it("waits for a newer in-flight connect and does not tear it down when it succeeds", async () => {
    const rig = createRig();
    const firstConnect = deferred<unknown>();
    const secondConnect = deferred<unknown>();
    let connectCalls = 0;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        const index = connectCalls;
        connectCalls += 1;
        rig.calls.push({ command, args });
        return index === 0 ? firstConnect.promise : secondConnect.promise;
      }
      return rig.invoke(command, args);
    };
    const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
    const first = client.connect({ request: () => null });
    const firstResult = first.then(
      () => null,
      (error: unknown) => error,
    );
    await flush();
    const second = client.connect({ request: () => null });
    await flush();
    expect(connectCalls).toBe(2);

    // The stale attempt resolves while the replacement connect is still in flight.
    firstConnect.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    });
    await flush();
    let firstSettled = false;
    void firstResult.then(() => {
      firstSettled = true;
    });
    await flush();
    expect(firstSettled).toBe(false);
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(0);

    secondConnect.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 2,
      pendingCount: 0,
      listenerCount: 1,
    });
    await expect(second).resolves.toMatchObject({ role: "plugin-ui", connected: true });
    const firstError = await firstResult;
    expect(String(firstError)).toContain("connection was cancelled");
    expect(firstSettled).toBe(true);
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(0);
    const events = HUB_PEER_EVENTS["plugin-ui"];
    expect(rig.listeners.get(events.request)?.size).toBe(1);
    expect(rig.listeners.get(events.notification)?.size).toBe(1);
    expect(client.connected).toBe(true);
    await client.dispose();
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(1);
  });

  it("cleans up a stale connect when the newer in-flight connect fails during listen", async () => {
    const rig = createRig();
    const firstConnect = deferred<unknown>();
    const secondListen = deferred<() => void>();
    let listenCalls = 0;
    const listen: typeof rig.listen = async (event, handler) => {
      listenCalls += 1;
      if (listenCalls === 3) return secondListen.promise;
      return rig.listen(event, handler);
    };
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        rig.calls.push({ command, args });
        return firstConnect.promise;
      }
      return rig.invoke(command, args);
    };
    const client = new HubPeerClient("plugin-ui", { invoke, listen });
    const first = client.connect({ request: () => null });
    const firstResult = first.then(
      () => null,
      (error: unknown) => error,
    );
    await flush();
    const second = client.connect({ request: () => null });
    const secondResult = second.then(
      () => null,
      (error: unknown) => error,
    );
    await flush();
    expect(listenCalls).toBe(3);

    firstConnect.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 1,
      pendingCount: 0,
      listenerCount: 1,
    });
    await flush();
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(0);

    secondListen.reject(new Error("second listen failed"));
    const secondError = await secondResult;
    const firstError = await firstResult;
    expect(String(secondError)).toContain("second listen failed");
    expect(String(firstError)).toContain("connection was cancelled");
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(1);
    expect(client.connected).toBe(false);
  });

  it("re-asserts the current connection when a superseded connect installs later in Rust", async () => {
    const rig = createRig();
    const firstConnect = deferred<unknown>();
    let connectCalls = 0;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        connectCalls += 1;
        rig.calls.push({ command, args });
        if (connectCalls === 1) return firstConnect.promise;
        return {
          role: "plugin-ui",
          connected: true,
          ownerLabel: "main",
          generation: connectCalls === 2 ? 2 : 4,
          pendingCount: 0,
          listenerCount: 1,
        };
      }
      return rig.invoke(command, args);
    };
    const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
    const first = client.connect({ request: () => null });
    const firstResult = first.then(
      () => null,
      (error: unknown) => error,
    );
    await flush();
    const second = client.connect({ request: () => null });
    await expect(second).resolves.toMatchObject({ connected: true, generation: 2 });

    // The stale attempt ran after the replacement in Rust, so its generation is higher.
    firstConnect.resolve({
      role: "plugin-ui",
      connected: true,
      ownerLabel: "main",
      generation: 3,
      pendingCount: 0,
      listenerCount: 1,
    });
    const firstError = await firstResult;
    expect(String(firstError)).toContain("connection was cancelled");
    expect(connectCalls).toBe(3);
    expect(client.status).toMatchObject({ connected: true, generation: 4 });
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(0);
    const events = HUB_PEER_EVENTS["plugin-ui"];
    expect(rig.listeners.get(events.request)?.size).toBe(1);
    expect(rig.listeners.get(events.notification)?.size).toBe(1);
    await client.dispose();
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(1);
  });

  it("propagates dispose failures after releasing local listeners", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const rig = createRig();
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_disconnect") {
          rig.calls.push({ command, args });
          throw new Error("disconnect failed");
        }
        return rig.invoke(command, args);
      };
      const client = new HubPeerClient("plugin-ui", { invoke, listen: rig.listen });
      await client.connect({ request: () => null });
      await expect(client.dispose()).rejects.toThrow(
        /failed to disconnect the plugin-ui hub peer: disconnect failed/,
      );
      const events = HUB_PEER_EVENTS["plugin-ui"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
      expect(client.connected).toBe(false);
      // Idempotent after the first dispose attempt.
      await expect(client.dispose()).resolves.toBeUndefined();
    } finally {
      errorSpy.mockRestore();
      warnSpy.mockRestore();
    }
  });

  it("reports a failed re-assert through onConnectionLost, clears local state and allows reconnect", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const rig = createRig();
      const firstConnect = deferred<unknown>();
      let connectCalls = 0;
      let failReassert = true;
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_connect") {
          connectCalls += 1;
          rig.calls.push({ command, args });
          if (connectCalls === 1) return firstConnect.promise;
          if (connectCalls === 3 && failReassert) throw new Error("reassert rejected");
          return {
            role: "plugin-ui",
            connected: true,
            ownerLabel: "main",
            generation: connectCalls === 2 ? 2 : connectCalls + 1,
            pendingCount: 0,
            listenerCount: 1,
          };
        }
        return rig.invoke(command, args);
      };
      const lost = vi.fn();
      const client = new HubPeerClient("plugin-ui", {
        invoke,
        listen: rig.listen,
        onConnectionLost: lost,
      });
      const first = client.connect({ request: () => null });
      const firstResult = first.then(
        () => null,
        (error: unknown) => error,
      );
      await flush();
      const second = client.connect({ request: () => null });
      await expect(second).resolves.toMatchObject({ connected: true, generation: 2 });

      // The stale attempt ran after the replacement in Rust, so its generation is higher and
      // triggers a re-assert (connect call 3), which fails.
      firstConnect.resolve({
        role: "plugin-ui",
        connected: true,
        ownerLabel: "main",
        generation: 3,
        pendingCount: 0,
        listenerCount: 1,
      });
      const firstError = await firstResult;
      expect(String(firstError)).toContain("connection was cancelled");
      await flush();

      expect(connectCalls).toBe(3);
      expect(lost).toHaveBeenCalledTimes(1);
      expect(lost.mock.calls[0]?.[0]).toMatchObject({ role: "plugin-ui" });
      expect(lost.mock.calls[0]?.[0]?.error).toBeInstanceOf(Error);
      expect(String(lost.mock.calls[0]?.[0]?.error)).toContain(
        "failed to re-assert the plugin-ui hub peer connection: reassert rejected",
      );
      expect(warnSpy).toHaveBeenCalledWith(
        expect.stringContaining(
          "failed to re-assert the plugin-ui hub peer connection: reassert rejected",
        ),
        expect.any(Error),
      );
      expect(client.connected).toBe(false);
      expect(client.status).toBeNull();
      const events = HUB_PEER_EVENTS["plugin-ui"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);

      // The cleared client rebuilds the connection on the next connect().
      failReassert = false;
      await expect(client.connect({ request: () => null })).resolves.toMatchObject({
        role: "plugin-ui",
        connected: true,
        generation: 5,
      });
      expect(connectCalls).toBe(4);
      expect(lost).toHaveBeenCalledTimes(1);
      expect(rig.listeners.get(events.request)?.size).toBe(1);
      expect(rig.listeners.get(events.notification)?.size).toBe(1);
      await client.dispose();
    } finally {
      warnSpy.mockRestore();
      errorSpy.mockRestore();
    }
  });

  it("isolates throwing connection-lost listeners and supports unsubscribe", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const rig = createRig();
      const firstConnect = deferred<unknown>();
      let connectCalls = 0;
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_connect") {
          connectCalls += 1;
          rig.calls.push({ command, args });
          if (connectCalls === 1) return firstConnect.promise;
          if (connectCalls === 3) return { role: "plugin-ui", connected: "yes" };
          return {
            role: "plugin-ui",
            connected: true,
            ownerLabel: "main",
            generation: 2,
            pendingCount: 0,
            listenerCount: 1,
          };
        }
        return rig.invoke(command, args);
      };
      const client = new HubPeerClient("plugin-ui", {
        invoke,
        listen: rig.listen,
        onConnectionLost: () => {
          throw new Error("listener boom");
        },
      });
      const unsubscribed = vi.fn();
      const unsubscribe = client.addConnectionLostListener(unsubscribed);
      unsubscribe();

      const first = client.connect({ request: () => null });
      const firstResult = first.then(
        () => null,
        (error: unknown) => error,
      );
      await flush();
      await expect(client.connect({ request: () => null })).resolves.toMatchObject({
        connected: true,
      });
      firstConnect.resolve({
        role: "plugin-ui",
        connected: true,
        ownerLabel: "main",
        generation: 3,
        pendingCount: 0,
        listenerCount: 1,
      });
      await firstResult;
      await flush();

      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("connection-lost listener failed"),
        expect.any(Error),
      );
      expect(unsubscribed).not.toHaveBeenCalled();
      expect(client.status).toBeNull();
      const events = HUB_PEER_EVENTS["plugin-ui"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
    } finally {
      warnSpy.mockRestore();
      errorSpy.mockRestore();
    }
  });

  it("does not report connection loss when a newer lifecycle event supersedes the re-assert", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const rig = createRig();
      const firstConnect = deferred<unknown>();
      const reassertGate = deferred<unknown>();
      let connectCalls = 0;
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_connect") {
          connectCalls += 1;
          rig.calls.push({ command, args });
          if (connectCalls === 1) return firstConnect.promise;
          if (connectCalls === 3) return reassertGate.promise;
          return {
            role: "plugin-ui",
            connected: true,
            ownerLabel: "main",
            generation: 2,
            pendingCount: 0,
            listenerCount: 1,
          };
        }
        return rig.invoke(command, args);
      };
      const lost = vi.fn();
      const client = new HubPeerClient("plugin-ui", {
        invoke,
        listen: rig.listen,
        onConnectionLost: lost,
      });
      const first = client.connect({ request: () => null });
      const firstResult = first.then(
        () => null,
        (error: unknown) => error,
      );
      await flush();
      await expect(client.connect({ request: () => null })).resolves.toMatchObject({
        connected: true,
      });
      firstConnect.resolve({
        role: "plugin-ui",
        connected: true,
        ownerLabel: "main",
        generation: 3,
        pendingCount: 0,
        listenerCount: 1,
      });
      await flush();
      expect(connectCalls).toBe(3);

      // An explicit disconnect supersedes the in-flight re-assert.
      await client.disconnect();
      reassertGate.reject(new Error("late reassert failure"));
      const firstError = await firstResult;
      expect(String(firstError)).toContain("connection was cancelled");
      await flush();
      expect(lost).not.toHaveBeenCalled();
      expect(client.connected).toBe(false);
      const events = HUB_PEER_EVENTS["plugin-ui"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
    } finally {
      warnSpy.mockRestore();
    }
  });
});
