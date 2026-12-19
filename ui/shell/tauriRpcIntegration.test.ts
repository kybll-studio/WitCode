import { describe, expect, it, vi } from "vitest";
import {
  ChannelClient,
  ChannelServer,
  CancellationTokenSource,
  Emitter,
  VSBuffer,
  type CancellationToken,
  type IChannel,
  type IDisposable,
  type IMessagePassingProtocol,
  type IServerChannel,
} from "@witcode/rpc";
import { decodeBase64, encodeBase64 } from "./tauriRpcCodec.js";
import { TauriRpcProtocol, TAURI_RPC_FRAME_EVENT } from "./tauriRpcProtocol.js";

type FrameListener = (event: { payload: unknown }) => void;

interface BackendConnection {
  id: string;
  server: ChannelServer<string>;
  receive: Emitter<VSBuffer>;
  closed: boolean;
}

interface BackendOptions {
  channelName?: string;
  initMode?: "during-open" | "after-open" | "manual";
  call?: (
    ctx: string,
    command: string,
    arg: unknown,
    token: CancellationToken,
  ) => Promise<unknown> | unknown;
  listen?: (
    ctx: string,
    event: string,
    arg: unknown,
    listener: (data: unknown) => void,
  ) => IDisposable;
  onOpen?: (
    connectionId: string,
    emitTextFrame: (connectionId: string, text: string) => void,
  ) => void;
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));
const flushDelay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

function createBackend(options: BackendOptions = {}) {
  const channelName = options.channelName ?? "test";
  const initMode = options.initMode ?? "during-open";
  const listeners = new Set<FrameListener>();
  const connections = new Map<string, BackendConnection>();
  const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const closedIds: string[] = [];
  let connectionSeq = 0;
  let connection: BackendConnection | null = null;

  const emitFrame = (connectionId: string, bytes: Uint8Array) => {
    const payload = { connectionId, frame: encodeBase64(bytes) };
    for (const listener of [...listeners]) listener({ payload });
  };
  const emitTextFrame = (connectionId: string, text: string) => {
    emitFrame(connectionId, new TextEncoder().encode(text));
  };
  const emitRaw = (payload: unknown) => {
    for (const listener of [...listeners]) listener({ payload });
  };

  const channel = {
    call: async (
      ctx: string,
      command: string,
      arg: unknown,
      token?: CancellationToken,
    ): Promise<unknown> => {
      if (!options.call) throw new Error(`Method not found: ${command}`);
      return await options.call(ctx, command, arg, token as CancellationToken);
    },
    listen: (ctx: string, event: string, arg: unknown) => {
      return (listener: (data: unknown) => void): IDisposable => {
        if (!options.listen) throw new Error(`Event not found: ${event}`);
        return options.listen(ctx, event, arg, listener);
      };
    },
  } as unknown as IServerChannel<string>;

  const invoke = async (command: string, args?: Record<string, unknown>): Promise<unknown> => {
    calls.push({ command, args });
    if (command === "witcode_rpc_open") {
      connectionSeq += 1;
      const connectionId = `conn-${connectionSeq}`;
      if (options.onOpen) options.onOpen(connectionId, emitTextFrame);

      const receive = new Emitter<VSBuffer>();
      let record: BackendConnection;
      const serverProtocol: IMessagePassingProtocol = {
        send: (buffer) => {
          if (record?.closed) return;
          emitFrame(connectionId, buffer.buffer);
        },
        onMessage: receive.event,
      };
      const server = new ChannelServer<string>(serverProtocol, "ctx", 1000, true);
      server.registerChannel(channelName, channel);
      record = { id: connectionId, server, receive, closed: false };
      connections.set(connectionId, record);
      connection = record;
      if (initMode === "during-open") {
        server.ready();
      } else if (initMode === "after-open") {
        setTimeout(() => {
          if (!record.closed) record.server.ready();
        }, 0);
      }
      return { connectionId };
    }
    if (command === "witcode_rpc_send") {
      const connectionId = String(args?.connectionId);
      const active = connections.get(connectionId);
      if (!active || active.closed) {
        throw `unknown RPC connection: ${connectionId}`;
      }
      const frame = args?.frame;
      if (typeof frame !== "string") throw "invalid base64 RPC frame: expected string";
      let bytes: Uint8Array;
      try {
        bytes = decodeBase64(frame);
      } catch (error) {
        throw `invalid base64 RPC frame: ${error instanceof Error ? error.message : String(error)}`;
      }
      active.receive.fire(VSBuffer.wrap(bytes));
      return undefined;
    }
    if (command === "witcode_rpc_close") {
      const connectionId = String(args?.connectionId);
      const active = connections.get(connectionId);
      if (active) {
        connections.delete(connectionId);
        active.closed = true;
        active.server.dispose();
        active.receive.dispose();
        closedIds.push(connectionId);
      }
      return undefined;
    }
    throw new Error(`unexpected command: ${command}`);
  };

  const listen = async <T,>(
    event: string,
    handler: (event: { payload: T }) => void,
  ): Promise<() => void> => {
    expect(event).toBe(TAURI_RPC_FRAME_EVENT);
    const listener = handler as FrameListener;
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  };

  return {
    invoke,
    listen,
    calls,
    connections,
    closedIds,
    options,
    emitFrame,
    emitTextFrame,
    emitRaw,
    get connection() {
      return connection;
    },
    get listenerCount() {
      return listeners.size;
    },
    get openCalls() {
      return calls.filter((entry) => entry.command === "witcode_rpc_open");
    },
    get sendCalls() {
      return calls.filter((entry) => entry.command === "witcode_rpc_send");
    },
  };
}

type TestChannel = {
  call: (command: string, arg?: unknown, token?: CancellationToken) => Promise<unknown>;
  listen: (event: string, arg?: unknown) => (listener: (data: unknown) => void) => IDisposable;
};

function getTestChannel(client: ChannelClient): TestChannel {
  return client.getChannel<IChannel>("test") as unknown as TestChannel;
}

async function openSession(backend: ReturnType<typeof createBackend>, clientMode?: string) {
  const protocol = await TauriRpcProtocol.open({
    invoke: backend.invoke,
    listen: backend.listen,
    clientMode,
  });
  const client = new ChannelClient(protocol);
  const channel = getTestChannel(client);
  return { protocol, client, channel };
}

describe("TauriRpcProtocol + ChannelClient integration", () => {
  it("completes the Initialize handshake and request/response round-trip", async () => {
    const backend = createBackend({
      call: async (_ctx, command, arg) => {
        if (command === "echo") return arg;
        if (command === "primitives") return { n: 7, ok: true, none: null, text: "你好", arr: [1, "two"] };
        throw new Error(`Method not found: ${command}`);
      },
    });
    const { protocol, channel } = await openSession(backend, "desktop");
    expect(protocol.currentConnectionId).toBe("conn-1");
    expect(backend.openCalls[0]).toEqual({
      command: "witcode_rpc_open",
      args: { clientMode: "desktop" },
    });

    await expect(channel.call("echo", { text: "hello", n: 7, list: [1, true, null] })).resolves.toEqual({
      text: "hello",
      n: 7,
      list: [1, true, null],
    });
    await expect(channel.call("primitives")).resolves.toEqual({
      n: 7,
      ok: true,
      none: null,
      text: "你好",
      arr: [1, "two"],
    });
    await protocol.close();
  });

  it("waits for a delayed Initialize frame before sending requests or EventListen", async () => {
    const listeners: Array<{ event: string; arg: unknown; listener: (data: unknown) => void }> = [];
    const backend = createBackend({
      initMode: "after-open",
      call: async (_ctx, command, arg) => ({ command, arg }),
      listen: (_ctx, event, arg, listener) => {
        listeners.push({ event, arg, listener });
        return { dispose() {} };
      },
    });
    const protocol = await TauriRpcProtocol.open({
      invoke: backend.invoke,
      listen: backend.listen,
    });
    const client = new ChannelClient(protocol);
    const channel = getTestChannel(client);

    const request = channel.call("echo", { early: true });
    const received: unknown[] = [];
    const subscription = channel.listen("tick", { filter: 1 })((payload) => received.push(payload));

    // Neither request frame should have been sent while Initialize is still pending.
    await Promise.resolve();
    await Promise.resolve();
    expect(backend.sendCalls).toHaveLength(0);

    await expect(request).resolves.toEqual({ command: "echo", arg: { early: true } });
    await flushDelay(10);
    expect(listeners).toHaveLength(1);
    expect(listeners[0]?.event).toBe("tick");
    expect(listeners[0]?.arg).toEqual({ filter: 1 });
    listeners[0]!.listener("update");
    expect(received).toEqual(["update"]);

    subscription.dispose();
    await protocol.close();
  });

  it("propagates structured PromiseError fields and PromiseErrorObj values", async () => {
    const backend = createBackend({
      call: async (_ctx, command) => {
        if (command === "failStructured") {
          const error = new Error("rate limited") as Error & Record<string, unknown>;
          error.name = "RateLimitError";
          error.stack = "line-1\nline-2";
          error.code = "RATE_LIMITED";
          error.kind = "quota";
          error.status = 429;
          error.retryAfterMs = 1500;
          error.data = { limit: 10, blob: new Uint8Array([1, 2, 3]) };
          error.detail = "detail text";
          error.details = [{ field: "x" }];
          error.taskId = "task-1";
          error.traceId = "trace-1";
          error.retryable = true;
          error.profileId = "profile-1";
          throw error;
        }
        if (command === "failThrownObject") {
          throw { reason: "teapot", status: 418 };
        }
        if (command === "failThrownString") {
          throw "plain failure";
        }
        return command;
      },
    });
    const { protocol, channel } = await openSession(backend);

    let caught: unknown;
    try {
      await channel.call("failStructured");
    } catch (error) {
      caught = error;
    }
    expect(caught).toBeInstanceOf(Error);
    const structured = caught as Error & Record<string, unknown>;
    expect(structured.message).toBe("rate limited");
    expect(structured.name).toBe("RateLimitError");
    expect(structured.stack).toBe("line-1\nline-2");
    expect(structured.code).toBe("RATE_LIMITED");
    expect(structured.kind).toBe("quota");
    expect(structured.status).toBe(429);
    expect(structured.retryAfterMs).toBe(1500);
    expect(structured.detail).toBe("detail text");
    expect(structured.details).toEqual([{ field: "x" }]);
    expect(structured.taskId).toBe("task-1");
    expect(structured.traceId).toBe("trace-1");
    expect(structured.retryable).toBe(true);
    expect(structured.profileId).toBe("profile-1");
    const data = structured.data as { limit: number; blob: unknown };
    expect(data.limit).toBe(10);
    expect(data.blob).toBeInstanceOf(Uint8Array);
    expect(Array.from(data.blob as Uint8Array)).toEqual([1, 2, 3]);

    await expect(channel.call("failThrownObject")).rejects.toEqual({ reason: "teapot", status: 418 });
    await expect(channel.call("failThrownString")).rejects.toBe("plain failure");
    await expect(channel.call("works")).resolves.toBe("works");
    await protocol.close();
  });

  it("supports event subscribe/fire/dispose, forwards EventListen args, and handles EventError", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const listenCalls: Array<{
        ctx: string;
        event: string;
        arg: unknown;
        listener: (data: unknown) => void;
      }> = [];
      let disposeCount = 0;
      const backend = createBackend({
        listen: (ctx, event, arg, listener) => {
          if (event === "denied") {
            const error = new Error("event denied by host");
            error.name = "AccessError";
            throw error;
          }
          listenCalls.push({ ctx, event, arg, listener });
          return {
            dispose() {
              disposeCount += 1;
            },
          };
        },
      });
      const { protocol, channel } = await openSession(backend);

      const events: unknown[] = [];
      const disposable = channel.listen("tick", { topic: "alpha" })((payload) => events.push(payload));
      await flush();
      expect(listenCalls).toHaveLength(1);
      expect(listenCalls[0]?.ctx).toBe("ctx");
      expect(listenCalls[0]?.event).toBe("tick");
      expect(listenCalls[0]?.arg).toEqual({ topic: "alpha" });

      listenCalls[0]!.listener("a");
      listenCalls[0]!.listener({ count: 2 });
      expect(events).toEqual(["a", { count: 2 }]);

      disposable.dispose();
      await flush();
      expect(disposeCount).toBe(1);
      listenCalls[0]!.listener("after-dispose");
      expect(events).toEqual(["a", { count: 2 }]);

      const deniedEvents: unknown[] = [];
      const denied = channel.listen("denied", { topic: "beta" })((payload) => deniedEvents.push(payload));
      await flush();
      expect(deniedEvents).toEqual([]);
      expect(errorSpy).toHaveBeenCalledWith(
        "RPC event subscription failed: test.denied",
        expect.objectContaining({ name: "AccessError", message: "event denied by host" }),
      );
      denied.dispose();
      await protocol.close();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("sends PromiseCancel for cancelled requests and rejects Cancelled", async () => {
    const started = deferred<void>();
    let serverToken: CancellationToken | null = null;
    let serverTokenCancelled = false;
    const backend = createBackend({
      call: async (_ctx, command, arg, token) => {
        if (command === "wait") {
          serverToken = token;
          token.onCancellationRequested(() => {
            serverTokenCancelled = true;
          });
          started.resolve();
          return await new Promise(() => {});
        }
        if (command === "echo") return arg;
        throw new Error(`Method not found: ${command}`);
      },
    });
    const { protocol, channel } = await openSession(backend);
    const cts = new CancellationTokenSource();
    const pending = channel.call("wait", null, cts.token);
    await started.promise;
    await flush();
    expect(serverToken).not.toBeNull();
    expect(serverTokenCancelled).toBe(false);

    cts.cancel();
    await expect(pending).rejects.toThrow("Cancelled");
    await flush();
    expect(serverTokenCancelled).toBe(true);
    await expect(channel.call("echo", "still-alive")).resolves.toBe("still-alive");

    cts.dispose();
    await protocol.close();
  });

  it("preserves nested Uint8Array markers and top-level binary values in both directions", async () => {
    const serverSeen: unknown[] = [];
    const backend = createBackend({
      call: async (_ctx, command, arg) => {
        serverSeen.push(arg);
        if (command === "binary") {
          return {
            topLevelBytes: new Uint8Array([0, 1, 2, 127, 128, 255]),
            nested: { deep: { data: new Uint8Array([9, 8, 7, 6]) } },
            list: [new Uint8Array([4, 5]), "text"],
            echoed: arg,
          };
        }
        if (command === "returnBytes") return new Uint8Array([10, 20, 30, 40]);
        if (command === "returnVSBuffer") return VSBuffer.fromString("vs-buffer");
        if (command === "echo") return arg;
        throw new Error(`Method not found: ${command}`);
      },
    });
    const { protocol, channel } = await openSession(backend);

    const arg = {
      payload: new Uint8Array([11, 22, 33]),
      nested: { blob: new Uint8Array([44, 55]) },
      list: [new Uint8Array([66]), { inner: new Uint8Array([77, 88]) }],
    };
    const result = (await channel.call("binary", arg)) as {
      topLevelBytes: unknown;
      nested: { deep: { data: unknown } };
      list: [unknown, string];
      echoed: {
        payload: unknown;
        nested: { blob: unknown };
        list: [unknown, { inner: unknown }];
      };
    };
    expect(result.topLevelBytes).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.topLevelBytes as Uint8Array)).toEqual([0, 1, 2, 127, 128, 255]);
    expect(result.nested.deep.data).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.nested.deep.data as Uint8Array)).toEqual([9, 8, 7, 6]);
    expect(result.list[0]).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.list[0] as Uint8Array)).toEqual([4, 5]);
    expect(result.list[1]).toBe("text");

    expect(result.echoed.payload).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.echoed.payload as Uint8Array)).toEqual([11, 22, 33]);
    expect(result.echoed.nested.blob).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.echoed.nested.blob as Uint8Array)).toEqual([44, 55]);
    expect(result.echoed.list[0]).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.echoed.list[0] as Uint8Array)).toEqual([66]);
    expect(result.echoed.list[1].inner).toBeInstanceOf(Uint8Array);
    expect(Array.from(result.echoed.list[1].inner as Uint8Array)).toEqual([77, 88]);

    const serverArg = serverSeen[0] as {
      payload: Uint8Array;
      nested: { blob: Uint8Array };
      list: [Uint8Array, { inner: Uint8Array }];
    };
    expect(serverArg.payload).toBeInstanceOf(Uint8Array);
    expect(Array.from(serverArg.payload)).toEqual([11, 22, 33]);
    expect(serverArg.nested.blob).toBeInstanceOf(Uint8Array);
    expect(Array.from(serverArg.nested.blob)).toEqual([44, 55]);
    expect(serverArg.list[0]).toBeInstanceOf(Uint8Array);
    expect(Array.from(serverArg.list[0] as Uint8Array)).toEqual([66]);
    expect(serverArg.list[1].inner).toBeInstanceOf(Uint8Array);
    expect(Array.from(serverArg.list[1].inner)).toEqual([77, 88]);

    const returnedBytes = await channel.call("returnBytes");
    expect(returnedBytes).toBeInstanceOf(Uint8Array);
    expect(Array.from(returnedBytes as Uint8Array)).toEqual([10, 20, 30, 40]);
    const returnedVSBuffer = (await channel.call("returnVSBuffer")) as VSBuffer;
    expect(returnedVSBuffer).toBeInstanceOf(VSBuffer);
    expect(returnedVSBuffer.toString()).toBe("vs-buffer");

    const topLevelArg = new Uint8Array([5, 4, 3, 2, 1]);
    await expect(channel.call("echo", topLevelArg)).resolves.toEqual(topLevelArg);
    await protocol.close();
  });

  it("round-trips large binary payloads through base64 Tauri frames", async () => {
    const size = 300 * 1024;
    const makePattern = () => {
      const bytes = new Uint8Array(size);
      for (let index = 0; index < size; index += 1) bytes[index] = (index * 17 + 3) & 0xff;
      return bytes;
    };
    const expected = makePattern();
    const backend = createBackend({
      call: async (_ctx, command, arg) => {
        if (command === "largeResponse") return { bytes: makePattern() };
        if (command === "largeEcho") return arg;
        throw new Error(`Method not found: ${command}`);
      },
    });
    const { protocol, channel } = await openSession(backend);

    const response = (await channel.call("largeResponse")) as { bytes: Uint8Array };
    expect(response.bytes).toBeInstanceOf(Uint8Array);
    expect(response.bytes.length).toBe(size);
    for (const index of [0, 1, 8191, 8192, 8193, size - 2, size - 1]) {
      expect(response.bytes[index]).toBe(expected[index]);
    }
    let responseMismatches = 0;
    for (let index = 0; index < size; index += 1) {
      if (response.bytes[index] !== expected[index]) responseMismatches += 1;
    }
    expect(responseMismatches).toBe(0);

    const echoed = (await channel.call("largeEcho", expected)) as Uint8Array;
    expect(echoed).toBeInstanceOf(Uint8Array);
    expect(echoed.length).toBe(size);
    let echoMismatches = 0;
    for (let index = 0; index < size; index += 1) {
      if (echoed[index] !== expected[index]) echoMismatches += 1;
    }
    expect(echoMismatches).toBe(0);
    await protocol.close();
  });

  it("resolves concurrent requests correctly when responses arrive out of order", async () => {
    const gates = new Map<string, ReturnType<typeof deferred<unknown>>>();
    const backend = createBackend({
      call: async (_ctx, command, arg) => {
        if (command !== "delayed") throw new Error(`Method not found: ${command}`);
        const key = String((arg as { key: string }).key);
        const gate = deferred<unknown>();
        gates.set(key, gate);
        return await gate.promise;
      },
    });
    const { protocol, channel } = await openSession(backend);

    let slowSettled = false;
    const slow = channel.call("delayed", { key: "slow" }).then((value) => {
      slowSettled = true;
      return value;
    });
    const fast = channel.call("delayed", { key: "fast" });
    await flush();
    expect(gates.has("slow")).toBe(true);
    expect(gates.has("fast")).toBe(true);

    gates.get("fast")!.resolve({ key: "fast", value: 2 });
    await expect(fast).resolves.toEqual({ key: "fast", value: 2 });
    await flush();
    expect(slowSettled).toBe(false);

    gates.get("slow")!.resolve({ key: "slow", value: 1 });
    await expect(slow).resolves.toEqual({ key: "slow", value: 1 });
    expect(slowSettled).toBe(true);
    await protocol.close();
  });

  it("isolates multiple connectionIds, filters broadcast frames, and cleans up on close", async () => {
    const backend = createBackend({
      call: async (_ctx, command, arg) => ({ command, arg }),
    });
    const sessionA = await openSession(backend);
    const sessionB = await openSession(backend);
    expect(sessionA.protocol.currentConnectionId).toBe("conn-1");
    expect(sessionB.protocol.currentConnectionId).toBe("conn-2");
    expect(backend.listenerCount).toBe(2);

    // Both clients use request id 0; broadcast responses must only resolve the matching connection.
    const [resultA, resultB] = await Promise.all([
      sessionA.channel.call("echo", { client: "A" }),
      sessionB.channel.call("echo", { client: "B" }),
    ]);
    expect(resultA).toEqual({ command: "echo", arg: { client: "A" } });
    expect(resultB).toEqual({ command: "echo", arg: { client: "B" } });

    // Closing A must not affect B.
    sessionA.client.dispose();
    await sessionA.protocol.close();
    expect(sessionA.protocol.currentConnectionId).toBeNull();
    expect(backend.closedIds).toEqual(["conn-1"]);
    expect(backend.listenerCount).toBe(1);
    await expect(sessionB.channel.call("echo", { client: "B2" })).resolves.toEqual({
      command: "echo",
      arg: { client: "B2" },
    });

    // A new connection ignores stale frames broadcast while it is still opening.
    backend.options.onOpen = (_connectionId, emitTextFrame) => {
      for (let index = 0; index < 70; index += 1) {
        emitTextFrame("stale-connection", `noise-${index}`);
      }
      emitTextFrame("conn-1", "late-from-closed-connection");
    };
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    let sessionC: Awaited<ReturnType<typeof openSession>>;
    try {
      sessionC = await openSession(backend);
    } finally {
      errorSpy.mockRestore();
    }
    expect(sessionC.protocol.currentConnectionId).toBe("conn-3");
    expect(backend.listenerCount).toBe(2);
    await expect(sessionC.channel.call("echo", { client: "C" })).resolves.toEqual({
      command: "echo",
      arg: { client: "C" },
    });
    await expect(sessionB.channel.call("echo", { client: "B3" })).resolves.toEqual({
      command: "echo",
      arg: { client: "B3" },
    });

    sessionB.client.dispose();
    sessionC.client.dispose();
    await sessionB.protocol.close();
    await sessionC.protocol.close();
    expect(backend.listenerCount).toBe(0);
  });

  it("cleans up pending requests, subscriptions and listeners without leaks on close", async () => {
    const pendingStarted = deferred<void>();
    let serverPendingCancelled = false;
    let subscriptionDisposed = 0;
    let listenStarted = 0;
    const backend = createBackend({
      call: async (_ctx, command, _arg, token) => {
        if (command === "pending") {
          token.onCancellationRequested(() => {
            serverPendingCancelled = true;
          });
          pendingStarted.resolve();
          return await new Promise(() => {});
        }
        throw new Error(`Method not found: ${command}`);
      },
      listen: (_ctx, _event, _arg, _listener) => {
        listenStarted += 1;
        return {
          dispose() {
            subscriptionDisposed += 1;
          },
        };
      },
    });
    const { protocol, client, channel } = await openSession(backend);

    const pending = channel.call("pending");
    const eventListener = vi.fn();
    const stopEvents = channel.listen("stream")(eventListener);
    await pendingStarted.promise;
    await flush();
    expect(listenStarted).toBe(1);
    expect(backend.connection).not.toBeNull();

    // Mirror main.tsx teardown order.
    client.dispose();
    const closePromise = protocol.close();
    await expect(pending).rejects.toMatchObject({
      name: "ConnectionClosed",
      message: "ChannelClient disposed",
    });
    await closePromise;
    await flush();

    expect(backend.closedIds).toEqual(["conn-1"]);
    expect(backend.connections.size).toBe(0);
    expect(subscriptionDisposed).toBe(1);
    expect(serverPendingCancelled).toBe(true);
    expect(backend.listenerCount).toBe(0);
    expect(protocol.currentConnectionId).toBeNull();
    expect(eventListener).not.toHaveBeenCalled();
    stopEvents.dispose();
    await expect(channel.call("pending")).rejects.toThrow("ChannelClient is disposed");
    expect(backend.closedIds).toEqual(["conn-1"]);
  });

  it("logs invalid base64 frames from Rust without breaking later valid responses", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const backend = createBackend({
        call: async (_ctx, command, arg) => ({ command, arg }),
      });
      const { protocol, channel } = await openSession(backend);
      backend.emitRaw({ connectionId: "conn-1", frame: "not*base64" });
      backend.emitRaw({ connectionId: "conn-1", frame: "" });
      backend.emitRaw({ connectionId: "conn-1" });
      backend.emitRaw(null);
      expect(errorSpy).toHaveBeenCalled();
      await expect(channel.call("echo", "after-bad-frames")).resolves.toEqual({
        command: "echo",
        arg: "after-bad-frames",
      });
      await protocol.close();
    } finally {
      errorSpy.mockRestore();
    }
  });
});
