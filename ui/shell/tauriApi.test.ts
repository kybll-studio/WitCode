import { beforeEach, describe, expect, it, vi } from "vitest";
import { VSBuffer } from "@witcode/rpc";
import { encodeBase64 } from "./tauriRpcCodec.js";
import { TauriRpcProtocol, TAURI_RPC_FRAME_EVENT } from "./tauriRpcProtocol.js";
import {
  createTauriPlatform,
  getTauriPlatformControl,
  TAURI_PLATFORM_EVENT,
} from "./tauriPlatform.js";

type EventHandler = (event: { payload: unknown }) => void;

const tauri = vi.hoisted(() => ({
  invokeImpl: async (
    _command: string,
    _args?: Record<string, unknown>,
  ): Promise<unknown> => undefined,
  listenImpl: async (_event: string, _handler: EventHandler): Promise<() => void> => () => {},
  invokeCalls: [] as Array<{ command: string; args?: Record<string, unknown> }>,
  listenCalls: [] as Array<{ event: string; handler: EventHandler }>,
  order: [] as string[],
  unlistenCount: 0,
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (command: string, args?: Record<string, unknown>) => {
    tauri.order.push(`invoke:${command}`);
    tauri.invokeCalls.push({ command, args });
    return tauri.invokeImpl(command, args);
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: (event: string, handler: EventHandler) => {
    tauri.order.push(`listen:${event}`);
    tauri.listenCalls.push({ event, handler });
    return tauri.listenImpl(event, handler);
  },
}));

let listeners: Map<string, Set<EventHandler>>;

function emit(event: string, payload: unknown): void {
  for (const handler of [...(listeners.get(event) ?? [])]) {
    handler({ payload });
  }
}

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

function framePayload(connectionId: string, text: string): { connectionId: string; frame: string } {
  return {
    connectionId,
    frame: encodeBase64(new TextEncoder().encode(text)),
  };
}

beforeEach(() => {
  tauri.invokeCalls.length = 0;
  tauri.listenCalls.length = 0;
  tauri.order.length = 0;
  tauri.unlistenCount = 0;
  tauri.invokeImpl = async () => undefined;
  listeners = new Map();
  tauri.listenImpl = async (event: string, handler: EventHandler) => {
    if (!listeners.has(event)) listeners.set(event, new Set());
    listeners.get(event)!.add(handler);
    return () => {
      listeners.get(event)?.delete(handler);
      tauri.unlistenCount += 1;
    };
  };
});

describe("default @tauri-apps/api wiring", () => {
  it("drives TauriRpcProtocol through the real invoke/listen defaults", async () => {
    tauri.invokeImpl = async (command) => {
      if (command === "witcode_rpc_open") {
        // Rust emits Initialize before the invoke response resolves.
        emit(TAURI_RPC_FRAME_EVENT, framePayload("conn-1", "init"));
        emit(TAURI_RPC_FRAME_EVENT, framePayload("other-conn", "ignore"));
        return { connectionId: "conn-1" };
      }
      if (command === "witcode_rpc_send" || command === "witcode_rpc_close") return undefined;
      throw new Error(`unexpected command: ${command}`);
    };

    const protocol = await TauriRpcProtocol.open({ clientMode: "desktop" });
    expect(tauri.order.slice(0, 2)).toEqual([
      `listen:${TAURI_RPC_FRAME_EVENT}`,
      "invoke:witcode_rpc_open",
    ]);
    expect(tauri.listenCalls[0]?.event).toBe(TAURI_RPC_FRAME_EVENT);
    expect(tauri.invokeCalls[0]).toEqual({
      command: "witcode_rpc_open",
      args: { clientMode: "desktop" },
    });
    expect(protocol.currentConnectionId).toBe("conn-1");

    const received: string[] = [];
    protocol.onMessage((message) => received.push(message.toString()));
    expect(received).toEqual(["init"]);

    emit(TAURI_RPC_FRAME_EVENT, framePayload("conn-1", "event-frame"));
    expect(received).toEqual(["init", "event-frame"]);

    protocol.send(VSBuffer.fromString("ping"));
    await protocol.drain();
    expect(tauri.invokeCalls.find((call) => call.command === "witcode_rpc_send")).toEqual({
      command: "witcode_rpc_send",
      args: {
        connectionId: "conn-1",
        frame: encodeBase64(new TextEncoder().encode("ping")),
      },
    });

    await protocol.close();
    expect(tauri.unlistenCount).toBe(1);
    expect(tauri.invokeCalls.at(-1)).toEqual({
      command: "witcode_rpc_close",
      args: { connectionId: "conn-1" },
    });
    const sendIndex = tauri.order.indexOf("invoke:witcode_rpc_send");
    const closeIndex = tauri.order.indexOf("invoke:witcode_rpc_close");
    expect(sendIndex).toBeGreaterThanOrEqual(0);
    expect(closeIndex).toBeGreaterThan(sendIndex);
  });

  it("drives createTauriPlatform calls, device id priming, subscriptions and disposal", async () => {
    tauri.invokeImpl = async (command, args) => {
      if (command === "witcode_platform_call") {
        if (args?.method === "getDeviceId") return "rust-device-id";
        return { method: args?.method, args: args?.args };
      }
      if (command === "witcode_platform_subscribe") {
        return { subscriptionId: "sub-default" };
      }
      if (command === "witcode_platform_unsubscribe") return undefined;
      throw new Error(`unexpected command: ${command}`);
    };

    const platform = createTauriPlatform();
    await expect(platform.getSystemLocale?.()).resolves.toEqual({
      method: "getSystemLocale",
      args: [],
    });
    expect(tauri.invokeCalls[0]).toEqual({
      command: "witcode_platform_call",
      args: { method: "getSystemLocale", args: [] },
    });

    const control = getTauriPlatformControl(platform);
    expect(control).not.toBeNull();
    await control!.primeDeviceId();
    expect(platform.getDeviceId()).toBe("rust-device-id");
    expect(tauri.invokeCalls.at(-1)).toEqual({
      command: "witcode_platform_call",
      args: { method: "getDeviceId", args: [] },
    });

    const received: unknown[] = [];
    const dispose = platform.onSettingsChanged!(
      ((payload: unknown) => {
        received.push(payload);
      }) as unknown as () => void,
    );
    await flush();
    expect(tauri.order).toContain(`listen:${TAURI_PLATFORM_EVENT}`);
    expect(tauri.listenCalls[0]?.event).toBe(TAURI_PLATFORM_EVENT);
    expect(
      tauri.invokeCalls.find((call) => call.command === "witcode_platform_subscribe"),
    ).toEqual({
      command: "witcode_platform_subscribe",
      args: { event: "onSettingsChanged", args: [] },
    });
    expect(
      tauri.order.indexOf(`listen:${TAURI_PLATFORM_EVENT}`),
    ).toBeLessThan(tauri.order.indexOf("invoke:witcode_platform_subscribe"));

    emit(TAURI_PLATFORM_EVENT, { subscriptionId: "sub-default", payload: { changed: true } });
    expect(received).toEqual([{ changed: true }]);

    dispose();
    await flush();
    expect(
      tauri.invokeCalls.find((call) => call.command === "witcode_platform_unsubscribe"),
    ).toEqual({
      command: "witcode_platform_unsubscribe",
      args: { subscriptionId: "sub-default" },
    });

    await control!.dispose();
    expect(tauri.unlistenCount).toBe(1);
    expect(listeners.get(TAURI_PLATFORM_EVENT)?.size ?? 0).toBe(0);
  });

  it("propagates default invoke rejections and normalizes missing commands", async () => {
    tauri.invokeImpl = async (command, args) => {
      if (command !== "witcode_platform_call") throw new Error(`unexpected command: ${command}`);
      if (args?.method === "listWSLDistros") {
        throw "Platform method not implemented: listWSLDistros";
      }
      if (args?.method === "getSystemLanguageTag") {
        throw "Command witcode_platform_call not found";
      }
      throw "some other failure";
    };
    const platform = createTauriPlatform();
    await expect(platform.listWSLDistros()).rejects.toThrow(
      "Platform method not implemented: listWSLDistros",
    );
    await expect(platform.getSystemLanguageTag?.()).rejects.toThrow(
      "Platform method not implemented: getSystemLanguageTag",
    );
    await expect(platform.getSystemLocale?.()).rejects.toThrow("some other failure");
  });
});
