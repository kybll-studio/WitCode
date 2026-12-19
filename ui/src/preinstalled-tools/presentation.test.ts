import { describe, expect, it } from "vitest";
import type { PreinstalledToolState } from "@witcode/shared/preinstalled-tools";
import {
  isPreinstalledToolsRuntimeAvailable,
  resolvePreinstalledToolsDialogView,
  type PreinstalledToolsSnapshot,
} from "@/preinstalled-tools/presentation.js";

const rustUnavailableSnapshot: PreinstalledToolsSnapshot = {
  autoInstallEnabled: false,
  tools: [],
  runtimeAvailable: false,
  unavailableReason: "installer-runtime-unavailable",
};

const tool: PreinstalledToolState = {
  agentEnabled: true,
  entryOutOfSync: false,
  toolId: "ripgrep",
  displayName: "ripgrep",
  status: "not-installed",
  target: {
    resourceId: "ripgrep-1.0.0",
    version: "1.0.0",
    archiveSizeBytes: 1024,
    installedSizeBytes: 4096,
  },
  installed: null,
};

describe("resolvePreinstalledToolsDialogView", () => {
  it("reports the honest runtime-unavailable state for the Rust snapshot", () => {
    expect(isPreinstalledToolsRuntimeAvailable(rustUnavailableSnapshot)).toBe(false);
    expect(resolvePreinstalledToolsDialogView(rustUnavailableSnapshot, false)).toEqual({
      kind: "runtime-unavailable",
      unavailableReason: "installer-runtime-unavailable",
      tools: [],
      autoInstallEnabled: false,
      canToggleAutoInstall: false,
      autoInstallDescriptionKey: "preinstalledTools.autoInstallUnavailable",
    });
  });

  it("fails closed when runtimeAvailable is missing or not a boolean true", () => {
    const legacy: PreinstalledToolsSnapshot = { autoInstallEnabled: false, tools: [] };
    expect(resolvePreinstalledToolsDialogView(legacy, false).kind).toBe("runtime-unavailable");
    expect(resolvePreinstalledToolsDialogView(legacy, false).canToggleAutoInstall).toBe(false);
    expect(
      resolvePreinstalledToolsDialogView(
        { ...rustUnavailableSnapshot, runtimeAvailable: "true" as unknown as boolean },
        false,
      ).kind,
    ).toBe("runtime-unavailable");
  });

  it("never renders tools or auto-install when the runtime is unavailable", () => {
    const view = resolvePreinstalledToolsDialogView(
      { ...rustUnavailableSnapshot, autoInstallEnabled: true, tools: [tool] },
      false,
    );
    expect(view.kind).toBe("runtime-unavailable");
    expect(view.tools).toEqual([]);
    expect(view.autoInstallEnabled).toBe(false);
    expect(view.canToggleAutoInstall).toBe(false);
  });

  it("keeps the unavailable reason only when it is a stable short code", () => {
    for (const reason of [
      "C:\\Users\\secret\\installer.exe",
      "/usr/local/bin/tool",
      "UPPER-CASE",
      "",
      "a".repeat(65),
      undefined,
      42,
    ]) {
      const view = resolvePreinstalledToolsDialogView(
        {
          ...rustUnavailableSnapshot,
          unavailableReason: reason as unknown as string,
        },
        false,
      );
      expect(view.unavailableReason).toBeNull();
      expect(view.kind).toBe("runtime-unavailable");
    }
  });

  it("shows a distinct empty state when the runtime is available but has no tools", () => {
    const view = resolvePreinstalledToolsDialogView(
      {
        autoInstallEnabled: true,
        tools: [],
        runtimeAvailable: true,
      },
      false,
    );
    expect(view).toEqual({
      kind: "empty",
      unavailableReason: null,
      tools: [],
      autoInstallEnabled: true,
      canToggleAutoInstall: true,
      autoInstallDescriptionKey: "preinstalledTools.autoInstallDescription",
    });
  });

  it("preserves normal tool rendering when a real runtime reports availability", () => {
    const view = resolvePreinstalledToolsDialogView(
      {
        autoInstallEnabled: false,
        tools: [tool],
        runtimeAvailable: true,
      },
      false,
    );
    expect(view.kind).toBe("tools");
    expect(view.tools).toEqual([tool]);
    expect(view.canToggleAutoInstall).toBe(true);
    expect(view.autoInstallEnabled).toBe(false);
    expect(view.autoInstallDescriptionKey).toBe("preinstalledTools.autoInstallDescription");
  });

  it("distinguishes loading from query failure", () => {
    expect(resolvePreinstalledToolsDialogView(null, false)).toMatchObject({
      kind: "loading",
      canToggleAutoInstall: false,
      autoInstallEnabled: false,
    });
    expect(resolvePreinstalledToolsDialogView(null, true)).toMatchObject({
      kind: "load-failed",
      tools: [],
      canToggleAutoInstall: false,
      autoInstallEnabled: false,
    });
  });

  it("prefers a pushed snapshot over an earlier query failure", () => {
    const view = resolvePreinstalledToolsDialogView(rustUnavailableSnapshot, true);
    expect(view.kind).toBe("runtime-unavailable");
  });
});
