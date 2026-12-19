import { describe, expect, it } from "vitest";
import type { WebRemoteControlStatus } from "@witcode/shared";
import {
  extractWebRemoteControlPairingCode,
  getWebRemoteControlRefreshState,
  isLoopbackWebRemoteControlConnectUrl,
  isWebRemoteControlLoopbackOnly,
  isWebRemoteControlStatusPayload,
  resolveWebRemoteControlDialogStatusUpdate,
  toWebRemoteControlExpiryDate,
} from "@/web-remote-control/domain/presentation.js";

const PAIR_CODE = "abcDEF0123456789_-AB";

function runningStatus(overrides: Partial<WebRemoteControlStatus> = {}): WebRemoteControlStatus {
  return {
    status: "running",
    sessionId: "session-1",
    windowControlSessionId: "session-1",
    deviceToken: "device-token",
    tokenKind: "window-pairing",
    expiresAt: 1_800_000_000,
    mobileConnected: false,
    qrUrl: `http://127.0.0.1:45123/remote#pair=${PAIR_CODE}`,
    connectUrl: `http://127.0.0.1:45123/remote#pair=${PAIR_CODE}`,
    workspacePath: "C:\\work\\project",
    ...overrides,
  };
}

describe("extractWebRemoteControlPairingCode", () => {
  it("extracts the exact pair= fragment parameter", () => {
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#pair=${PAIR_CODE}`),
    ).toBe(PAIR_CODE);
  });

  it("matches Rust extract_pairing_code for multi-parameter fragments", () => {
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#theme=dark&pair=${PAIR_CODE}`),
    ).toBe(PAIR_CODE);
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#pair=${PAIR_CODE}&theme=dark`),
    ).toBe(PAIR_CODE);
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#pair=first&pair=second`),
    ).toBe("first");
  });

  it("returns null for lookalike parameters such as #xpair=", () => {
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#xpair=${PAIR_CODE}`),
    ).toBeNull();
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#apair=${PAIR_CODE}`),
    ).toBeNull();
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#Pair=${PAIR_CODE}`),
    ).toBeNull();
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#pair =${PAIR_CODE}`),
    ).toBeNull();
  });

  it("does not read query parameters or fragments without pair=", () => {
    expect(extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote?pair=${PAIR_CODE}`)).toBeNull();
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote?pair=${PAIR_CODE}#theme=dark`),
    ).toBeNull();
    expect(extractWebRemoteControlPairingCode("http://127.0.0.1:45123/remote#other=1")).toBeNull();
    expect(extractWebRemoteControlPairingCode("http://127.0.0.1:45123/remote")).toBeNull();
  });

  it("returns null for empty values and stops at the first pair= parameter like Rust", () => {
    expect(extractWebRemoteControlPairingCode("http://127.0.0.1:45123/remote#pair=")).toBeNull();
    expect(
      extractWebRemoteControlPairingCode(`http://127.0.0.1:45123/remote#pair=&pair=${PAIR_CODE}`),
    ).toBeNull();
    expect(extractWebRemoteControlPairingCode(undefined)).toBeNull();
    expect(extractWebRemoteControlPairingCode("")).toBeNull();
  });

  it("keeps everything after pair= verbatim and uses only the first '#'", () => {
    expect(extractWebRemoteControlPairingCode("http://127.0.0.1:45123/remote#pair=a=b")).toBe("a=b");
    expect(extractWebRemoteControlPairingCode("http://127.0.0.1:45123/remote#x#pair=abc")).toBeNull();
    expect(
      extractWebRemoteControlPairingCode("http://127.0.0.1:45123/remote#pair=abc#tail"),
    ).toBe("abc#tail");
  });
});

describe("loopback connect url detection", () => {
  it("recognizes loopback hosts and rejects remote hosts", () => {
    expect(isLoopbackWebRemoteControlConnectUrl("http://127.0.0.1:45123/remote#pair=x")).toBe(true);
    expect(isLoopbackWebRemoteControlConnectUrl("http://[::1]:45123/remote#pair=x")).toBe(true);
    expect(isLoopbackWebRemoteControlConnectUrl("http://localhost:45123/remote#pair=x")).toBe(true);
    expect(isLoopbackWebRemoteControlConnectUrl("https://relay.example.com/remote#pair=x")).toBe(false);
    expect(isLoopbackWebRemoteControlConnectUrl("http://192.168.1.5:45123/remote#pair=x")).toBe(false);
    expect(isLoopbackWebRemoteControlConnectUrl("not a url")).toBe(false);
    expect(isLoopbackWebRemoteControlConnectUrl(undefined)).toBe(false);
  });

  it("treats missing connectUrl as loopback-only because desktop only wires loopback", () => {
    expect(isWebRemoteControlLoopbackOnly(undefined)).toBe(true);
    expect(isWebRemoteControlLoopbackOnly("  ")).toBe(true);
    expect(isWebRemoteControlLoopbackOnly("http://127.0.0.1:45123/remote#pair=x")).toBe(true);
    expect(isWebRemoteControlLoopbackOnly("https://relay.example.com/remote#pair=x")).toBe(false);
  });
});

describe("toWebRemoteControlExpiryDate", () => {
  it("treats expiresAt as Unix seconds", () => {
    const date = toWebRemoteControlExpiryDate(1_800_000_000);
    expect(date).not.toBeNull();
    expect(date?.getTime()).toBe(1_800_000_000_000);
  });

  it("returns null for missing or invalid values", () => {
    expect(toWebRemoteControlExpiryDate(undefined)).toBeNull();
    expect(toWebRemoteControlExpiryDate(0)).toBeNull();
    expect(toWebRemoteControlExpiryDate(-5)).toBeNull();
    expect(toWebRemoteControlExpiryDate(Number.NaN)).toBeNull();
    expect(toWebRemoteControlExpiryDate(Number.POSITIVE_INFINITY)).toBeNull();
    expect(toWebRemoteControlExpiryDate(1e300)).toBeNull();
  });
});

describe("isWebRemoteControlStatusPayload", () => {
  it("accepts status payloads with a known status kind", () => {
    expect(isWebRemoteControlStatusPayload({ status: "idle" })).toBe(true);
    expect(isWebRemoteControlStatusPayload(runningStatus())).toBe(true);
    expect(isWebRemoteControlStatusPayload({ status: "auth-required" })).toBe(true);
  });

  it("rejects malformed payloads", () => {
    expect(isWebRemoteControlStatusPayload(null)).toBe(false);
    expect(isWebRemoteControlStatusPayload(undefined)).toBe(false);
    expect(isWebRemoteControlStatusPayload("idle")).toBe(false);
    expect(isWebRemoteControlStatusPayload({})).toBe(false);
    expect(isWebRemoteControlStatusPayload({ status: "unknown" })).toBe(false);
    expect(isWebRemoteControlStatusPayload({ status: 1 })).toBe(false);
  });
});

describe("getWebRemoteControlRefreshState", () => {
  it("allows refresh while waiting for the phone with a connect url", () => {
    expect(getWebRemoteControlRefreshState(runningStatus())).toEqual({
      disabled: false,
      reason: null,
    });
  });

  it("disables refresh while the phone is connected", () => {
    expect(getWebRemoteControlRefreshState(runningStatus({ status: "active", mobileConnected: true }))).toEqual({
      disabled: true,
      reason: "connected",
    });
    expect(getWebRemoteControlRefreshState(runningStatus({ mobileConnected: true }))).toEqual({
      disabled: true,
      reason: "connected",
    });
  });

  it("disables refresh while a session is starting or connecting", () => {
    expect(getWebRemoteControlRefreshState(runningStatus({ status: "starting" }))).toEqual({
      disabled: true,
      reason: "inProgress",
    });
    expect(getWebRemoteControlRefreshState(runningStatus({ status: "connecting" }))).toEqual({
      disabled: true,
      reason: "inProgress",
    });
  });

  it("disables refresh while loading or refreshing", () => {
    expect(getWebRemoteControlRefreshState(runningStatus(), { loading: true })).toEqual({
      disabled: true,
      reason: "busy",
    });
    expect(getWebRemoteControlRefreshState(runningStatus(), { refreshing: true })).toEqual({
      disabled: true,
      reason: "busy",
    });
  });

  it("disables refresh when no connect url is available", () => {
    expect(getWebRemoteControlRefreshState({ status: "idle" })).toEqual({
      disabled: true,
      reason: "unavailable",
    });
    expect(getWebRemoteControlRefreshState({ status: "error" })).toEqual({
      disabled: true,
      reason: "unavailable",
    });
    expect(
      getWebRemoteControlRefreshState(runningStatus({ connectUrl: "   " })),
    ).toEqual({ disabled: true, reason: "unavailable" });
  });
});

describe("resolveWebRemoteControlDialogStatusUpdate", () => {
  const target = { workspacePath: "C:\\work\\project" };

  it("applies idle status when there is no local start error", () => {
    const localError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "bind failed",
    };
    const update = resolveWebRemoteControlDialogStatusUpdate(
      localError,
      { status: "idle" },
      target,
      { preserveLocalError: false },
    );
    expect(update).toEqual({ status: { status: "idle" }, clearLocalError: false });
  });

  it("keeps the local start error when polling or events report idle", () => {
    const localError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "bind failed",
    };
    const update1 = resolveWebRemoteControlDialogStatusUpdate(
      localError,
      { status: "idle" },
      target,
      { preserveLocalError: true },
    );
    expect(update1.status).toBe(localError);
    expect(update1.clearLocalError).toBe(false);

    const update2 = resolveWebRemoteControlDialogStatusUpdate(
      localError,
      { status: "idle" },
      target,
    );
    expect(update2).toEqual({ status: { status: "idle" }, clearLocalError: false });
  });

  it("applies a real session for the same target and clears the local error", () => {
    const localError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "bind failed",
    };
    const running = runningStatus();
    const update = resolveWebRemoteControlDialogStatusUpdate(localError, running, target, {
      preserveLocalError: true,
    });
    expect(update).toEqual({ status: running, clearLocalError: true });
  });

  it("clears the local error when auth-required replaces it", () => {
    const localError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "remote auth is required",
    };
    expect(
      resolveWebRemoteControlDialogStatusUpdate(localError, { status: "auth-required" }, target, {
        preserveLocalError: true,
      }),
    ).toEqual({ status: { status: "auth-required" }, clearLocalError: true });
  });

  it("does not clear the local error when an error state is applied", () => {
    const localError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "bind failed",
    };
    const backendError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "controller failed",
    };
    const update = resolveWebRemoteControlDialogStatusUpdate(
      localError,
      backendError,
      target,
      { preserveLocalError: true },
    );
    expect(update).toEqual({ status: backendError, clearLocalError: false });
  });

  it("ignores statuses for other targets even with a local error preserved", () => {
    const localError: WebRemoteControlStatus = {
      status: "error",
      workspacePath: target.workspacePath,
      error: "bind failed",
    };
    const otherTarget = runningStatus({
      workspacePath: "C:\\work\\other",
      connectUrl: "http://127.0.0.1:45123/remote#pair=other",
      qrUrl: "http://127.0.0.1:45123/remote#pair=other",
    });
    const update = resolveWebRemoteControlDialogStatusUpdate(
      localError,
      otherTarget,
      target,
      { preserveLocalError: true },
    );
    expect(update).toEqual({ status: localError, clearLocalError: false });
  });

  it("deduplicates unchanged statuses", () => {
    const current = runningStatus();
    const update = resolveWebRemoteControlDialogStatusUpdate(current, runningStatus(), target);
    expect(update).toEqual({ status: current, clearLocalError: false });
    expect(update.status).toBe(current);
  });

  it("applies reusable connected sessions from another workspace", () => {
    const current: WebRemoteControlStatus = { status: "idle" };
    const active = runningStatus({
      status: "active",
      mobileConnected: true,
      workspacePath: "C:\\work\\other",
    });
    const update = resolveWebRemoteControlDialogStatusUpdate(current, active, target);
    expect(update).toEqual({ status: active, clearLocalError: false });
  });
});
