import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { IPlatformService, WebRemoteControlStatus } from "@witcode/shared";
import { subscribeWebRemoteControlStatusChanged } from "@/hooks/useWebRemoteControlStatus.js";

type StatusPlatform = Pick<IPlatformService, "onWebRemoteControlStatusChanged">;

type LoggingToggleGlobal = typeof globalThis & {
  __WITCODE_RENDERER_DISABLE_LOGGING__?: boolean;
};

const runningStatus: WebRemoteControlStatus = {
  status: "running",
  sessionId: "session-1",
  windowControlSessionId: "session-1",
  mobileConnected: false,
  connectUrl: "http://127.0.0.1:45123/remote#pair=abcDEF0123456789_-AB",
  qrUrl: "http://127.0.0.1:45123/remote#pair=abcDEF0123456789_-AB",
  workspacePath: "C:\\work\\project",
};

beforeEach(() => {
  // logger 在模块加载时缓存 console 引用，直接 spy console 拦不到；用工程提供的全局开关静音测试日志。
  (globalThis as LoggingToggleGlobal).__WITCODE_RENDERER_DISABLE_LOGGING__ = true;
});

afterEach(() => {
  vi.restoreAllMocks();
  delete (globalThis as LoggingToggleGlobal).__WITCODE_RENDERER_DISABLE_LOGGING__;
});

describe("subscribeWebRemoteControlStatusChanged", () => {
  it("forwards valid platform status events and disposes the subscription once", () => {
    let captured: ((status: WebRemoteControlStatus) => void) | undefined;
    const dispose = vi.fn();
    const onWebRemoteControlStatusChanged = vi.fn(
      (handler: (status: WebRemoteControlStatus) => void) => {
        captured = handler;
        return dispose;
      },
    );
    const platform: StatusPlatform = { onWebRemoteControlStatusChanged };
    const received: WebRemoteControlStatus[] = [];

    const unsubscribe = subscribeWebRemoteControlStatusChanged(platform, (status) => {
      received.push(status);
    });

    expect(onWebRemoteControlStatusChanged).toHaveBeenCalledTimes(1);
    expect(captured).toBeTypeOf("function");

    captured?.(runningStatus);
    expect(received).toEqual([runningStatus]);

    unsubscribe();
    unsubscribe();
    expect(dispose).toHaveBeenCalledTimes(1);
  });

  it("returns a safe no-op when the platform or event subscription is unavailable", () => {
    expect(() => subscribeWebRemoteControlStatusChanged(null, () => {})).not.toThrow();
    expect(() => subscribeWebRemoteControlStatusChanged(undefined, () => {})).not.toThrow();
    expect(() => subscribeWebRemoteControlStatusChanged({}, () => {})).not.toThrow();

    const nonFunction = subscribeWebRemoteControlStatusChanged(
      { onWebRemoteControlStatusChanged: true } as unknown as StatusPlatform,
      () => {},
    );
    expect(() => nonFunction()).not.toThrow();
  });

  it("fails safe when subscribing throws so polling keeps working", () => {
    const platform: StatusPlatform = {
      onWebRemoteControlStatusChanged: vi.fn(() => {
        throw new Error("subscribe failed");
      }),
    };

    let unsubscribe: (() => void) | undefined;
    expect(() => {
      unsubscribe = subscribeWebRemoteControlStatusChanged(platform, () => {});
    }).not.toThrow();
    expect(() => unsubscribe?.()).not.toThrow();
  });

  it("ignores malformed event payloads instead of forwarding them to the UI", () => {
    let captured: ((status: unknown) => void) | undefined;
    const platform: StatusPlatform = {
      onWebRemoteControlStatusChanged: (handler) => {
        captured = handler as (status: unknown) => void;
        return () => {};
      },
    };
    const received: WebRemoteControlStatus[] = [];

    subscribeWebRemoteControlStatusChanged(platform, (status) => {
      received.push(status);
    });
    captured?.(null);
    captured?.({ status: "bogus" });
    captured?.({ status: "idle" });

    expect(received).toEqual([{ status: "idle" }]);
  });

  it("isolates handler throws and keeps delivering later events", () => {
    let captured: ((status: WebRemoteControlStatus) => void) | undefined;
    const dispose = vi.fn();
    const platform: StatusPlatform = {
      onWebRemoteControlStatusChanged: (handler) => {
        captured = handler;
        return dispose;
      },
    };
    const received: WebRemoteControlStatus[] = [];

    const unsubscribe = subscribeWebRemoteControlStatusChanged(platform, (status) => {
      received.push(status);
      throw new Error("handler exploded");
    });

    expect(() => captured?.(runningStatus)).not.toThrow();
    expect(() => captured?.({ status: "idle" })).not.toThrow();
    expect(received).toEqual([runningStatus, { status: "idle" }]);
    expect(dispose).not.toHaveBeenCalled();

    unsubscribe();
    expect(dispose).toHaveBeenCalledTimes(1);
  });

  it("swallows disposer failures and treats a missing disposer as a no-op", () => {
    const platformWithThrowingDisposer: StatusPlatform = {
      onWebRemoteControlStatusChanged: () => () => {
        throw new Error("dispose failed");
      },
    };
    const unsubscribeThrowing = subscribeWebRemoteControlStatusChanged(
      platformWithThrowingDisposer,
      () => {},
    );
    expect(() => unsubscribeThrowing()).not.toThrow();

    const platformWithMissingDisposer = {
      onWebRemoteControlStatusChanged: () => undefined,
    } as unknown as StatusPlatform;
    const unsubscribeMissing = subscribeWebRemoteControlStatusChanged(
      platformWithMissingDisposer,
      () => {},
    );
    expect(() => unsubscribeMissing()).not.toThrow();
  });
});
