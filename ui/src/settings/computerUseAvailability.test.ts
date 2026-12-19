import { describe, expect, it } from "vitest";
import {
  resolveComputerUseAvailability,
  resolveComputerUseSettingsPlan,
} from "./computerUseAvailability.js";

describe("resolveComputerUseSettingsPlan (M1)", () => {
  it("keeps settings and hides permission rows for a local macOS workspace without onboarding", () => {
    const availability = resolveComputerUseAvailability({
      isDesktop: true,
      isMacDesktop: true,
      workspaceIdentity: undefined,
    });
    expect(availability).toEqual({ kind: "local-macos", supported: true });
    const plan = resolveComputerUseSettingsPlan({
      availability,
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(plan.showSettings).toBe(true);
    expect(plan.showMacPermissionRows).toBe(false);
    expect(plan.showLocalMacPermissionUnavailableNotice).toBe(true);
    expect(plan.unsupportedDescriptionId).toBeNull();
  });

  it("shows macOS permission rows when onboarding capability is available", () => {
    const plan = resolveComputerUseSettingsPlan({
      availability: { kind: "local-macos", supported: true },
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: true,
    });
    expect(plan).toEqual({
      showSettings: true,
      showMacPermissionRows: true,
      showLocalMacPermissionUnavailableNotice: false,
      unsupportedDescriptionId: null,
    });
  });

  it("shows Windows settings without macOS permission rows", () => {
    const plan = resolveComputerUseSettingsPlan({
      availability: { kind: "local-windows", supported: true },
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(plan).toEqual({
      showSettings: true,
      showMacPermissionRows: false,
      showLocalMacPermissionUnavailableNotice: false,
      unsupportedDescriptionId: null,
    });
  });

  it("selects remote, Linux and local descriptions for unsupported environments", () => {
    const remotePlan = resolveComputerUseSettingsPlan({
      availability: { kind: "remote-ssh", supported: false },
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(remotePlan).toEqual({
      showSettings: false,
      showMacPermissionRows: false,
      showLocalMacPermissionUnavailableNotice: false,
      unsupportedDescriptionId: "settings.computerUse.unsupported.remoteDescription",
    });

    const linuxPlan = resolveComputerUseSettingsPlan({
      availability: { kind: "local-linux", supported: false },
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(linuxPlan.unsupportedDescriptionId).toBe(
      "settings.computerUse.unsupported.linuxDescription",
    );
    expect(linuxPlan.showSettings).toBe(false);

    const webPlan = resolveComputerUseSettingsPlan({
      availability: { kind: "web", supported: false },
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(webPlan.unsupportedDescriptionId).toBe(
      "settings.computerUse.unsupported.remoteDescription",
    );

    // 输入不一致（availability 声称本地支持但 workspace 实际是远端）时不暴露本地写操作。
    const mismatchedLocal = resolveComputerUseSettingsPlan({
      availability: { kind: "local-macos", supported: true },
      isLocalWorkspace: false,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(mismatchedLocal.showSettings).toBe(false);
    expect(mismatchedLocal.unsupportedDescriptionId).toBe(
      "settings.computerUse.unsupported.remoteDescription",
    );

    // 未知本地 kind 回退到本地不可用文案，而不是远端文案。
    const unknownLocal = resolveComputerUseSettingsPlan({
      availability: { kind: "local-linux", supported: true },
      isLocalWorkspace: true,
      supportsLocalMacPermissionOnboarding: false,
    });
    expect(unknownLocal.showSettings).toBe(false);
    expect(unknownLocal.unsupportedDescriptionId).toBe(
      "settings.computerUse.unsupported.localDescription",
    );
  });
});
