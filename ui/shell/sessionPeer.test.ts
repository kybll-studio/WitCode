import { describe, expect, it, vi } from "vitest";
import { HUB_PEER_EVENTS, HubPeerClient } from "./hubPeer.js";
import { SessionMentionPeer, SESSION_MENTION_METHOD } from "./sessionPeer.js";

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

function connectedStatus(role: string, generation: number) {
  return {
    role,
    connected: true,
    ownerLabel: "main",
    generation,
    pendingCount: 0,
    listenerCount: 1,
  };
}

function createRig() {
  const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const listeners = new Map<string, Set<HubListener>>();
  const connectGates: Array<() => Promise<unknown>> = [];
  let connectCount = 0;
  const invoke = async (
    command: string,
    args?: Record<string, unknown>,
  ): Promise<unknown> => {
    calls.push({ command, args });
    if (command === "witcode_hub_peer_connect") {
      connectCount += 1;
      const gate = connectGates.shift();
      if (gate) return gate();
      return connectedStatus(String(args?.role), connectCount);
    }
    if (command === "witcode_hub_peer_disconnect") {
      return {
        role: String(args?.role),
        connected: false,
        ownerLabel: null,
        generation: connectCount + 1,
        pendingCount: 0,
        listenerCount: 0,
      };
    }
    if (command === "witcode_hub_peer_respond") return true;
    throw new Error("unexpected command: " + command);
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
    for (const listener of [...(listeners.get(event) ?? [])]) {
      listener({ payload });
    }
  };
  return {
    calls,
    listeners,
    invoke,
    listen,
    emit,
    get connectCount() {
      return connectCount;
    },
    pushConnect(gate: () => Promise<unknown>) {
      connectGates.push(gate);
    },
  };
}

const connectCalls = (rig: ReturnType<typeof createRig>) =>
  rig.calls.filter((call) => call.command === "witcode_hub_peer_connect");

const respondCalls = (rig: ReturnType<typeof createRig>) =>
  rig.calls.filter((call) => call.command === "witcode_hub_peer_respond");

describe("SessionMentionPeer", () => {
  it("dedupes concurrent start() calls, answers requests and disposes", async () => {
    const rig = createRig();
    const peer = new SessionMentionPeer({ invoke: rig.invoke, listen: rig.listen });
    const first = peer.start();
    const second = peer.start();
    await expect(Promise.all([first, second])).resolves.toEqual([
      expect.objectContaining({ role: "session-agent", connected: true }),
      expect.objectContaining({ role: "session-agent", connected: true }),
    ]);
    expect(connectCalls(rig)).toHaveLength(1);
    expect(peer.status).toMatchObject({ role: "session-agent", connected: true });
    const events = HUB_PEER_EVENTS["session-agent"];
    expect(rig.listeners.get(events.request)?.size).toBe(1);
    expect(rig.listeners.get(events.notification)?.size).toBe(1);

    rig.emit(events.request, { requestId: 7, method: SESSION_MENTION_METHOD, params: {} });
    rig.emit(events.request, { requestId: 8, method: "other.method", params: {} });
    await flush();
    expect(respondCalls(rig).map((call) => call.args?.outcome)).toEqual([
      { kind: "error", code: "unavailable", message: expect.stringContaining("mention.callTool") },
      { kind: "error", code: "unavailable", message: expect.stringContaining("other.method") },
    ]);

    await peer.dispose();
    expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
    expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);
    expect(
      rig.calls.filter((call) => call.command === "witcode_hub_peer_disconnect"),
    ).toHaveLength(1);
  });

  it("reconnects on the next start() after the connection is cleared", async () => {
    const rig = createRig();
    const client = new HubPeerClient("session-agent", {
      invoke: rig.invoke,
      listen: rig.listen,
    });
    const peer = new SessionMentionPeer({
      invoke: rig.invoke,
      listen: rig.listen,
      peerClient: client,
    });
    await expect(peer.start()).resolves.toMatchObject({ connected: true });
    expect(connectCalls(rig)).toHaveLength(1);

    // External/connection-loss cleanup leaves the client disconnected; the cached resolved
    // start promise must not be returned again.
    await client.disconnect();
    expect(client.connected).toBe(false);
    await expect(peer.start()).resolves.toMatchObject({ connected: true });
    expect(connectCalls(rig)).toHaveLength(2);
    expect(peer.status).toMatchObject({ connected: true });
    await peer.dispose();
  });

  it("reports a failed re-assert, clears cached start state and reconnects via start()", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const rig = createRig();
      const firstConnect = deferred<unknown>();
      let call = 0;
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_hub_peer_connect") {
          call += 1;
          rig.calls.push({ command, args });
          if (call === 1) return firstConnect.promise;
          if (call === 2) return connectedStatus("session-agent", 2);
          if (call === 3) throw new Error("reassert rejected");
          return connectedStatus("session-agent", 5);
        }
        return rig.invoke(command, args);
      };
      const client = new HubPeerClient("session-agent", {
        invoke,
        listen: rig.listen,
      });
      const onConnectionLost = vi.fn();
      const peer = new SessionMentionPeer({
        invoke,
        listen: rig.listen,
        peerClient: client,
        onConnectionLost,
      });

      const first = peer.start();
      const firstResult = first.then(
        () => null,
        (error: unknown) => error,
      );
      await flush();
      expect(call).toBe(1);

      // A superseding connect installs generation 2; the stale connect then installs
      // generation 3 in Rust, triggering a re-assert that fails.
      await expect(client.connect({ request: () => null })).resolves.toMatchObject({
        connected: true,
        generation: 2,
      });
      firstConnect.resolve(connectedStatus("session-agent", 3));
      const firstError = await firstResult;
      expect(String(firstError)).toContain("connection was cancelled");
      await flush();

      expect(call).toBe(3);
      expect(onConnectionLost).toHaveBeenCalledTimes(1);
      expect(onConnectionLost.mock.calls[0]?.[0]).toMatchObject({
        role: "session-agent",
      });
      expect(String(onConnectionLost.mock.calls[0]?.[0]?.error)).toContain(
        "failed to re-assert the session-agent hub peer connection: reassert rejected",
      );
      expect(client.connected).toBe(false);
      expect(peer.status).toBeNull();
      const events = HUB_PEER_EVENTS["session-agent"];
      expect(rig.listeners.get(events.request)?.size ?? 0).toBe(0);
      expect(rig.listeners.get(events.notification)?.size ?? 0).toBe(0);

      // The next start() rebuilds the connection with the peer's own request handler.
      await expect(peer.start()).resolves.toMatchObject({
        role: "session-agent",
        connected: true,
        generation: 5,
      });
      expect(call).toBe(4);
      expect(rig.listeners.get(events.request)?.size).toBe(1);
      await peer.dispose();
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("retries start() after a failed connect", async () => {
    const rig = createRig();
    let fail = true;
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_hub_peer_connect") {
        rig.calls.push({ command, args });
        if (fail) throw new Error("host rejected connect");
        return connectedStatus("session-agent", 2);
      }
      return rig.invoke(command, args);
    };
    const peer = new SessionMentionPeer({ invoke, listen: rig.listen });
    await expect(peer.start()).rejects.toThrow(/host rejected connect/);
    fail = false;
    await expect(peer.start()).resolves.toMatchObject({ connected: true });
    expect(connectCalls(rig)).toHaveLength(2);
    await peer.dispose();
  });

  it("does not invoke the bridge on dispose before start and rejects later start calls", async () => {
    const rig = createRig();
    const peer = new SessionMentionPeer({ invoke: rig.invoke, listen: rig.listen });
    await peer.dispose();
    expect(rig.calls).toHaveLength(0);
    await expect(peer.start()).rejects.toThrow("session mention peer is disposed");
  });
});
