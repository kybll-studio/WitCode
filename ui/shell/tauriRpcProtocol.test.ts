import { describe, expect, it, vi } from "vitest";
import { VSBuffer } from "@witcode/rpc";
import { encodeBase64 } from "./tauriRpcCodec.js";
import { TauriRpcProtocol, TAURI_RPC_FRAME_EVENT } from "./tauriRpcProtocol.js";

type FrameListener = (event: { payload: unknown }) => void;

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

function framePayload(connectionId: string, text: string): { payload: { connectionId: string; frame: string } } {
  return {
    payload: {
      connectionId,
      frame: encodeBase64(new TextEncoder().encode(text)),
    },
  };
}

function createHarness() {
  const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const listeners = new Set<FrameListener>();
  let unlistenCount = 0;
  const listen = async <T,>(
    event: string,
    handler: (event: { payload: T }) => void,
  ): Promise<() => void> => {
    expect(event).toBe(TAURI_RPC_FRAME_EVENT);
    const listener = handler as FrameListener;
    listeners.add(listener);
    return () => {
      unlistenCount += 1;
      listeners.delete(listener);
    };
  };
  const invoke = async (command: string, args?: Record<string, unknown>): Promise<unknown> => {
    calls.push({ command, args });
    if (command === "witcode_rpc_open") {
      // Simulate Rust sending Initialize immediately before the invoke promise resolves.
      emitRaw(framePayload("conn-1", "init"));
      emitRaw(framePayload("other-connection", "drop-me"));
      return { connectionId: "conn-1" };
    }
    return undefined;
  };
  const emitRaw = (event: { payload: unknown }) => {
    for (const listener of [...listeners]) listener(event);
  };
  return {
    calls,
    invoke,
    listen,
    emitRaw,
    emitFrame(connectionId: string, text: string) {
      emitRaw(framePayload(connectionId, text));
    },
    get unlistenCount() {
      return unlistenCount;
    },
    get listenerCount() {
      return listeners.size;
    },
  };
}

describe("TauriRpcProtocol", () => {
  it("listens before open, buffers early frames and filters by connectionId", async () => {
    const harness = createHarness();
    const protocol = await TauriRpcProtocol.open({
      invoke: harness.invoke,
      listen: harness.listen,
      clientMode: "desktop",
    });
    expect(harness.calls[0]).toEqual({ command: "witcode_rpc_open", args: { clientMode: "desktop" } });
    expect(harness.listenerCount).toBe(1);
    expect(protocol.currentConnectionId).toBe("conn-1");

    const received: string[] = [];
    protocol.onMessage((message) => received.push(message.toString()));
    // Early Initialize frame was buffered before open resolved and is replayed on subscribe.
    expect(received).toEqual(["init"]);

    harness.emitFrame("conn-1", "second");
    harness.emitFrame("other-connection", "ignored");
    expect(received).toEqual(["init", "second"]);

    protocol.send(VSBuffer.fromString("ping"));
    protocol.send(VSBuffer.fromString("pong"));
    await protocol.close();
    expect(harness.unlistenCount).toBe(1);
    expect(harness.listenerCount).toBe(0);

    const sendCalls = harness.calls.filter((call) => call.command === "witcode_rpc_send");
    expect(sendCalls.map((call) => call.args?.connectionId)).toEqual(["conn-1", "conn-1"]);
    expect(sendCalls.map((call) => call.args?.frame)).toEqual([
      encodeBase64(new TextEncoder().encode("ping")),
      encodeBase64(new TextEncoder().encode("pong")),
    ]);
    expect(harness.calls.at(-1)).toEqual({
      command: "witcode_rpc_close",
      args: { connectionId: "conn-1" },
    });
  });

  it("delivers frames that arrive after open without buffering", async () => {
    const harness = createHarness();
    const protocol = await TauriRpcProtocol.open({
      invoke: harness.invoke,
      listen: harness.listen,
    });
    const received: string[] = [];
    protocol.onMessage((message) => received.push(message.toString()));
    harness.emitFrame("conn-1", "after");
    expect(received).toEqual(["init", "after"]);
    await protocol.close();
  });

  it("omits clientMode when not provided and rejects invalid open responses", async () => {
    const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
    let unlistenCount = 0;
    const listen = async () => () => {
      unlistenCount += 1;
    };
    for (const badResponse of [null, undefined, "conn", {}, { connectionId: "" }, { connectionId: 7 }]) {
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        calls.push({ command, args });
        return badResponse;
      };
      await expect(TauriRpcProtocol.open({ invoke, listen })).rejects.toThrow(
        /invalid connectionId/,
      );
      await flush();
      expect(calls[0]).toEqual({ command: "witcode_rpc_open", args: {} });
    }
    expect(unlistenCount).toBe(6);
  });

  it("cleans up the frame listener when open fails and propagates listen failures", async () => {
    const calls: string[] = [];
    let unlistenCount = 0;
    const listenOk = async () => {
      calls.push("listen");
      return () => {
        unlistenCount += 1;
      };
    };
    const openFailure = new Error("host init failed");
    const invokeFail = async (command: string) => {
      calls.push(command);
      if (command === "witcode_rpc_open") throw openFailure;
      return undefined;
    };
    await expect(
      TauriRpcProtocol.open({ invoke: invokeFail, listen: listenOk }),
    ).rejects.toBe(openFailure);
    await flush();
    expect(calls).toEqual(["listen", "witcode_rpc_open"]);
    expect(unlistenCount).toBe(1);

    let invokeCalled = false;
    const listenFail = new Error("listen failed");
    const invokeUnused = async () => {
      invokeCalled = true;
      return { connectionId: "conn-1" };
    };
    await expect(
      TauriRpcProtocol.open({
        invoke: invokeUnused,
        listen: async () => {
          throw listenFail;
        },
      }),
    ).rejects.toBe(listenFail);
    expect(invokeCalled).toBe(false);
  });

  it("logs and ignores malformed frames without breaking later delivery", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const harness = createHarness();
      const protocol = await TauriRpcProtocol.open({
        invoke: harness.invoke,
        listen: harness.listen,
      });
      const received: string[] = [];
      protocol.onMessage((message) => received.push(message.toString()));
      harness.emitRaw({ payload: null });
      harness.emitRaw({ payload: [] });
      harness.emitRaw({ payload: { connectionId: "conn-1" } });
      harness.emitRaw({ payload: { connectionId: "", frame: "aGk=" } });
      harness.emitRaw({ payload: { connectionId: "conn-1", frame: "" } });
      harness.emitRaw({ payload: { connectionId: "conn-1", frame: "not*base64" } });
      harness.emitFrame("conn-1", "ok");
      expect(received).toEqual(["init", "ok"]);
      expect(errorSpy).toHaveBeenCalled();
      await protocol.close();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("keeps the newest pre-open frames when sibling connections flood the buffer", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const listeners = new Set<FrameListener>();
      const openGate = deferred<{ connectionId: string }>();
      let unlistenCount = 0;
      const listen = async <T,>(event: string, handler: (event: { payload: T }) => void) => {
        expect(event).toBe(TAURI_RPC_FRAME_EVENT);
        listeners.add(handler as FrameListener);
        return () => {
          unlistenCount += 1;
          listeners.delete(handler as FrameListener);
        };
      };
      const invoke = async (command: string) => {
        if (command === "witcode_rpc_open") return openGate.promise;
        return undefined;
      };
      const emit = (payload: unknown) => {
        for (const listener of [...listeners]) listener({ payload });
      };
      const opening = TauriRpcProtocol.open({ invoke, listen });
      await flush();
      expect(listeners.size).toBe(1);
      for (let index = 0; index < 70; index += 1) {
        emit(framePayload("sibling-connection", `noise-${index}`).payload);
      }
      emit(framePayload("conn-1", "init").payload);
      openGate.resolve({ connectionId: "conn-1" });
      const protocol = await opening;
      const received: string[] = [];
      protocol.onMessage((message) => received.push(message.toString()));
      expect(received).toEqual(["init"]);
      expect(errorSpy).toHaveBeenCalled();
      await protocol.close();
      expect(unlistenCount).toBe(1);
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("buffers incoming frames until the first listener attaches, in arrival order", async () => {
    const harness = createHarness();
    // Override open so no early frame is emitted during open; frames arrive before onMessage.
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_rpc_open") return { connectionId: "conn-1" };
      return harness.invoke(command, args);
    };
    const protocol = await TauriRpcProtocol.open({ invoke, listen: harness.listen });
    harness.emitFrame("conn-1", "first");
    harness.emitFrame("conn-1", "second");
    harness.emitFrame("other", "ignored");

    const receivedA: string[] = [];
    const receivedB: string[] = [];
    const disposableA = protocol.onMessage((message) => receivedA.push(message.toString()));
    protocol.onMessage((message) => receivedB.push(message.toString()));
    expect(receivedA).toEqual(["first", "second"]);
    // The buffered frames belong to the first listener that drained them.
    expect(receivedB).toEqual([]);

    harness.emitFrame("conn-1", "third");
    expect(receivedA).toEqual(["first", "second", "third"]);
    expect(receivedB).toEqual(["third"]);

    disposableA.dispose();
    harness.emitFrame("conn-1", "fourth");
    expect(receivedA).toEqual(["first", "second", "third"]);
    expect(receivedB).toEqual(["third", "fourth"]);
    await protocol.close();

    const lateReceived: string[] = [];
    const lateDisposable = protocol.onMessage((message) => lateReceived.push(message.toString()));
    lateDisposable.dispose();
    harness.emitFrame("conn-1", "after-close");
    expect(lateReceived).toEqual([]);
  });

  it("isolates a throwing message listener so other listeners and later frames continue", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const harness = createHarness();
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_rpc_open") return { connectionId: "conn-1" };
        return harness.invoke(command, args);
      };
      const protocol = await TauriRpcProtocol.open({
        invoke,
        listen: harness.listen,
      });
      const received: string[] = [];
      const throwingReceived: string[] = [];
      protocol.onMessage((message) => {
        const text = message.toString();
        throwingReceived.push(text);
        if (text === "boom") throw new Error("listener boom");
      });
      protocol.onMessage((message) => received.push(message.toString()));
      expect(errorSpy).not.toHaveBeenCalled();

      harness.emitFrame("conn-1", "boom");
      harness.emitFrame("conn-1", "second");
      expect(throwingReceived).toEqual(["boom", "second"]);
      expect(received).toEqual(["boom", "second"]);
      expect(errorSpy).toHaveBeenCalledTimes(1);
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] rpc message listener threw",
        expect.objectContaining({ message: "listener boom" }),
      );

      const sendCallsBefore = harness.calls.filter((call) => call.command === "witcode_rpc_send").length;
      protocol.send(VSBuffer.fromString("still-open"));
      await protocol.drain();
      expect(harness.calls.filter((call) => call.command === "witcode_rpc_send")).toHaveLength(
        sendCallsBefore + 1,
      );
      await protocol.close();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("isolates a throwing listener while replaying pending incoming frames", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const harness = createHarness();
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_rpc_open") return { connectionId: "conn-1" };
        return harness.invoke(command, args);
      };
      const protocol = await TauriRpcProtocol.open({
        invoke,
        listen: harness.listen,
      });
      // Frames arrive before any listener is attached and are replayed on first subscription.
      harness.emitFrame("conn-1", "pending-1");
      harness.emitFrame("conn-1", "pending-2");
      const seen: string[] = [];
      const throwingDisposable = protocol.onMessage((message) => {
        const text = message.toString();
        seen.push(text);
        if (text === "pending-1") throw new Error("pending replay boom");
      });
      expect(seen).toEqual(["pending-1", "pending-2"]);
      expect(errorSpy).toHaveBeenCalledTimes(1);
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] rpc message listener threw",
        expect.objectContaining({ message: "pending replay boom" }),
      );
      throwingDisposable.dispose();

      const received: string[] = [];
      protocol.onMessage((message) => received.push(message.toString()));
      harness.emitFrame("conn-1", "after");
      expect(received).toEqual(["after"]);
      await protocol.close();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("serializes sends in order and drain() waits for the queued frames", async () => {
    const harness = createHarness();
    const gates: Array<ReturnType<typeof deferred<void>>> = [];
    const sendStarts: string[] = [];
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_rpc_send") {
        sendStarts.push(String(args?.frame));
        const gate = deferred<void>();
        gates.push(gate);
        await gate.promise;
        return undefined;
      }
      return harness.invoke(command, args);
    };
    const protocol = await TauriRpcProtocol.open({ invoke, listen: harness.listen });
    protocol.onMessage(() => {});
    protocol.send(VSBuffer.fromString("a"));
    protocol.send(VSBuffer.fromString("b"));
    protocol.send(VSBuffer.fromString("c"));
    await flush();
    expect(sendStarts).toHaveLength(1);

    let drained = false;
    const drainPromise = protocol.drain().then(() => {
      drained = true;
    });

    gates[0]!.resolve();
    await flush();
    expect(sendStarts).toHaveLength(2);
    expect(drained).toBe(false);

    gates[1]!.resolve();
    await flush();
    expect(sendStarts).toHaveLength(3);

    gates[2]!.resolve();
    await drainPromise;
    expect(drained).toBe(true);
    expect(sendStarts).toEqual([
      encodeBase64(new TextEncoder().encode("a")),
      encodeBase64(new TextEncoder().encode("b")),
      encodeBase64(new TextEncoder().encode("c")),
    ]);
    await protocol.close();
  });

  it("logs send failures, continues sending, and rejects bad buffer encodings", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const harness = createHarness();
      let sendAttempts = 0;
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        if (command === "witcode_rpc_send") {
          sendAttempts += 1;
          if (sendAttempts === 1) throw new Error("send failed");
          return undefined;
        }
        return harness.invoke(command, args);
      };
      const protocol = await TauriRpcProtocol.open({ invoke, listen: harness.listen });
      protocol.send(VSBuffer.fromString("first"));
      protocol.send({
        buffer: "not-bytes" as unknown as Uint8Array,
        byteLength: 9,
      } as VSBuffer);
      protocol.send(VSBuffer.fromString("second"));
      await protocol.drain();
      await flush();
      expect(sendAttempts).toBe(2);
      expect(errorSpy).toHaveBeenCalled();
      const sendCalls = harness.calls.filter((call) => call.command === "witcode_rpc_send");
      expect(sendCalls).toHaveLength(0);
      await protocol.close();
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("logs and drops sends before open and after close", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
      const invoke = async (command: string, args?: Record<string, unknown>) => {
        calls.push({ command, args });
        if (command === "witcode_rpc_open") return { connectionId: "conn-1" };
        return undefined;
      };
      const listen = async () => () => {};
      // Access the private constructor through a runtime cast to exercise the pre-open guard.
      const UninitializedProtocol = TauriRpcProtocol as unknown as new (
        invokeFn: typeof invoke,
        listenFn: typeof listen,
      ) => TauriRpcProtocol;
      const uninitialized = new UninitializedProtocol(invoke, listen);
      uninitialized.send(VSBuffer.fromString("too-early"));
      expect(calls).toHaveLength(0);
      expect(errorSpy).toHaveBeenCalledWith(expect.stringContaining("before connection opened"));

      const protocol = await TauriRpcProtocol.open({ invoke, listen });
      protocol.send(VSBuffer.fromString("first"));
      await protocol.close();
      const sendCountAfterClose = calls.filter((call) => call.command === "witcode_rpc_send").length;
      protocol.send(VSBuffer.fromString("too-late"));
      await flush();
      expect(calls.filter((call) => call.command === "witcode_rpc_send")).toHaveLength(
        sendCountAfterClose,
      );
      expect(errorSpy).toHaveBeenCalledWith(expect.stringContaining("after protocol dispose"));
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("close removes the listener, waits for queued sends, invokes close once and is idempotent", async () => {
    const harness = createHarness();
    const sendGate = deferred<void>();
    const events: string[] = [];
    const invoke = async (command: string, args?: Record<string, unknown>) => {
      if (command === "witcode_rpc_send") {
        events.push("send-start");
        await sendGate.promise;
        events.push("send-done");
        return undefined;
      }
      if (command === "witcode_rpc_close") {
        events.push("close-invoke");
        await harness.invoke(command, args);
        return undefined;
      }
      return harness.invoke(command, args);
    };
    const protocol = await TauriRpcProtocol.open({ invoke, listen: harness.listen });
    const received: string[] = [];
    protocol.onMessage((message) => received.push(message.toString()));
    protocol.send(VSBuffer.fromString("pending"));
    await flush();
    expect(events).toEqual(["send-start"]);

    const closeFirst = protocol.close();
    const closeSecond = protocol.close();
    expect(closeSecond).toBe(closeFirst);
    await flush();
    expect(harness.unlistenCount).toBe(1);
    expect(events).toEqual(["send-start"]);

    // Frames and sends after close starts are ignored.
    harness.emitFrame("conn-1", "late");
    protocol.send(VSBuffer.fromString("late-send"));
    expect(received).toEqual(["init"]);

    sendGate.resolve();
    await closeFirst;
    expect(events).toEqual(["send-start", "send-done", "close-invoke"]);
    const closeCalls = harness.calls.filter((call) => call.command === "witcode_rpc_close");
    expect(closeCalls).toHaveLength(1);
    await protocol.close();
    expect(harness.calls.filter((call) => call.command === "witcode_rpc_close")).toHaveLength(1);
  });

  it("dispose() triggers close and keeps close errors contained", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      let closeCalled = 0;
      let unlistenCount = 0;
      const listen = async () => {
        return () => {
          unlistenCount += 1;
        };
      };
      const invoke = async (command: string) => {
        if (command === "witcode_rpc_open") return { connectionId: "conn-1" };
        if (command === "witcode_rpc_close") {
          closeCalled += 1;
          throw new Error("close failed");
        }
        return undefined;
      };
      const protocol = await TauriRpcProtocol.open({ invoke, listen });
      protocol.dispose();
      await flush();
      await flush();
      expect(unlistenCount).toBe(1);
      expect(closeCalled).toBe(1);
      expect(errorSpy).toHaveBeenCalledWith("[witcode-shell] witcode_rpc_close failed", expect.any(Error));
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("contains unlisten failures during close and open-error cleanup", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      let closed = 0;
      const listen = async () => () => {
        throw new Error("unlisten failed");
      };
      const invoke = async (command: string) => {
        if (command === "witcode_rpc_open") return { connectionId: "conn-1" };
        if (command === "witcode_rpc_close") closed += 1;
        return undefined;
      };
      const protocol = await TauriRpcProtocol.open({ invoke, listen });
      await protocol.close();
      expect(closed).toBe(1);
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] failed to remove rpc frame listener",
        expect.any(Error),
      );

      await expect(
        TauriRpcProtocol.open({
          invoke: async () => {
            throw new Error("open failed");
          },
          listen,
        }),
      ).rejects.toThrow("open failed");
    } finally {
      errorSpy.mockRestore();
    }
  });
});
