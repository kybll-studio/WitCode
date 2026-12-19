import { beforeEach, describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";

const h = vi.hoisted(() => {
  type Options = {
    onConnectionLost?: (failure: { role: string; error: Error }) => void;
  };
  class SandboxHost {
    options: Options;
    peerStatus: Record<string, unknown> | null = null;
    bindSurfaceLister = vi.fn();
    dispose = vi.fn(async () => {});
    start = vi.fn(async () => {
      this.peerStatus = {
        role: "plugin-ui",
        connected: true,
        ownerLabel: "main",
        generation: 1,
        pendingCount: 0,
        listenerCount: 2,
      };
      return this.peerStatus;
    });
    constructor(options: Options) {
      this.options = options;
      h.sandboxHosts.push(this);
    }
    fireConnectionLost(error: Error) {
      this.peerStatus = null;
      this.options.onConnectionLost?.({ role: "plugin-ui", error });
    }
  }
  class SessionPeer {
    options: Options;
    status: Record<string, unknown> | null = null;
    dispose = vi.fn(async () => {});
    start = vi.fn(async () => {
      this.status = {
        role: "session-agent",
        connected: true,
        ownerLabel: "main",
        generation: 2,
        pendingCount: 0,
        listenerCount: 1,
      };
      return this.status;
    });
    constructor(options: Options) {
      this.options = options;
      h.sessionPeers.push(this);
    }
    fireConnectionLost(error: Error) {
      this.status = null;
      this.options.onConnectionLost?.({ role: "session-agent", error });
    }
  }
  return {
    SandboxHost,
    SessionPeer,
    sandboxHosts: [] as SandboxHost[],
    sessionPeers: [] as SessionPeer[],
  };
});

vi.mock("./pluginSandbox.js", () => ({
  PluginSandboxHost: h.SandboxHost,
}));

vi.mock("./sessionPeer.js", () => ({
  SessionMentionPeer: h.SessionPeer,
}));

import {
  createTauriPlatform,
  getTauriPlatformControl,
  type PlatformFailure,
} from "./tauriPlatform.js";

beforeEach(() => {
  h.sandboxHosts.length = 0;
  h.sessionPeers.length = 0;
});

describe("createTauriPlatform hub peer connection-lost wiring", () => {
  it("reports plugin-ui and session-agent losses through onPlatformError and diagnostics", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const onPlatformError = vi.fn<(failure: PlatformFailure) => void>();
    try {
      const platform: IPlatformService = createTauriPlatform({
        invoke: vi.fn(async () => null) as never,
        listen: vi.fn(async () => () => {}) as never,
        onPlatformError,
      });
      const control = getTauriPlatformControl(platform)!;
      await expect(control.startPluginUiPeer(null)).resolves.toMatchObject({
        role: "plugin-ui",
        connected: true,
      });
      await expect(control.startSessionPeer()).resolves.toMatchObject({
        role: "session-agent",
        connected: true,
      });
      expect(control.getDiagnostics().peers["plugin-ui"].status).toMatchObject({
        connected: true,
      });
      expect(control.getDiagnostics().peers["session-agent"].status).toMatchObject({
        connected: true,
      });

      h.sandboxHosts[0]!.fireConnectionLost(new Error("plugin reassert rejected"));
      h.sessionPeers[0]!.fireConnectionLost(new Error("session reassert rejected"));

      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] plugin-ui hub peer connection lost",
        expect.any(Error),
      );
      expect(errorSpy).toHaveBeenCalledWith(
        "[witcode-shell] session-agent hub peer connection lost",
        expect.any(Error),
      );
      expect(onPlatformError).toHaveBeenCalledTimes(2);
      expect(onPlatformError.mock.calls[0]?.[0]).toMatchObject({
        source: "peer-start",
        name: "plugin-ui",
        message: "plugin reassert rejected",
      });
      expect(onPlatformError.mock.calls[1]?.[0]).toMatchObject({
        source: "peer-start",
        name: "session-agent",
        message: "session reassert rejected",
      });

      const diagnostics = control.getDiagnostics();
      expect(diagnostics.failures).toHaveLength(2);
      expect(diagnostics.peers["plugin-ui"].status).toBeNull();
      expect(diagnostics.peers["plugin-ui"].lastFailure).toMatchObject({
        source: "peer-start",
        name: "plugin-ui",
        message: "plugin reassert rejected",
      });
      expect(diagnostics.peers["session-agent"].status).toBeNull();
      expect(diagnostics.peers["session-agent"].lastFailure).toMatchObject({
        source: "peer-start",
        name: "session-agent",
        message: "session reassert rejected",
      });
    } finally {
      errorSpy.mockRestore();
    }
  });
});
