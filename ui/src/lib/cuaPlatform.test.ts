import { afterEach, describe, expect, it, vi } from "vitest";
import { createTauriPlatform } from "../../shell/tauriPlatform.js";
import {
  isCuaPermissionOnboardingCapabilityAvailable,
  supportsLocalMacCuaPermissionOnboarding,
  supportsLocalMacCuaWorkspace,
  supportsLocalWindowsCuaEntry,
} from "./cuaPlatform.js";

const MAC_UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_5) AppleWebKit/605.1.15";
const WINDOWS_UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
const IOS_UA = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15";
const LINUX_UA = "Mozilla/5.0 (X11; Linux x86_64)";

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("supportsLocalMacCuaPermissionOnboarding", () => {
  it("requires macOS desktop UA and a callable onboarding method (upstream preload)", () => {
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    const onboarding = vi.fn();
    expect(supportsLocalMacCuaPermissionOnboarding({ openCuaPermissionOnboarding: onboarding })).toBe(
      true,
    );
    expect(supportsLocalMacCuaPermissionOnboarding({ openCuaPermissionOnboarding: undefined })).toBe(
      false,
    );
    expect(supportsLocalMacCuaPermissionOnboarding(null)).toBe(false);
  });

  it("rejects non-macOS desktop, iOS and plain web UAs even when the method exists", () => {
    const platform = { openCuaPermissionOnboarding: vi.fn() };
    for (const userAgent of [WINDOWS_UA, LINUX_UA, IOS_UA, ""]) {
      vi.stubGlobal("navigator", { userAgent });
      expect(supportsLocalMacCuaPermissionOnboarding(platform)).toBe(false);
    }
  });

  it("treats an explicit cuaPermissionOnboardingSupported=false marker as unavailable", () => {
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    const onboarding = vi.fn();
    expect(
      supportsLocalMacCuaPermissionOnboarding({
        openCuaPermissionOnboarding: onboarding,
        cuaPermissionOnboardingSupported: false,
      }),
    ).toBe(false);
    expect(
      supportsLocalMacCuaPermissionOnboarding({
        openCuaPermissionOnboarding: onboarding,
        cuaPermissionOnboardingSupported: true,
      }),
    ).toBe(true);
  });

  it("gates the Tauri desktop platform off on macOS because onboarding is unimplemented", () => {
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    const platform = createTauriPlatform({
      invoke: async () => null,
      listen: async () => () => {},
    });
    expect(typeof platform.openCuaPermissionOnboarding).toBe("function");
    expect(
      (platform as unknown as { cuaPermissionOnboardingSupported?: unknown })
        .cuaPermissionOnboardingSupported,
    ).toBe(false);
    expect(supportsLocalMacCuaPermissionOnboarding(platform)).toBe(false);
    expect(isCuaPermissionOnboardingCapabilityAvailable(platform)).toBe(false);
  });
});

describe("isCuaPermissionOnboardingCapabilityAvailable", () => {
  it("requires a callable onboarding method and does not accept an explicit false marker", () => {
    const onboarding = vi.fn();
    expect(
      isCuaPermissionOnboardingCapabilityAvailable({ openCuaPermissionOnboarding: onboarding }),
    ).toBe(true);
    expect(
      isCuaPermissionOnboardingCapabilityAvailable({
        openCuaPermissionOnboarding: onboarding,
        cuaPermissionOnboardingSupported: true,
      }),
    ).toBe(true);
    expect(
      isCuaPermissionOnboardingCapabilityAvailable({
        openCuaPermissionOnboarding: onboarding,
        cuaPermissionOnboardingSupported: false,
      }),
    ).toBe(false);
    expect(
      isCuaPermissionOnboardingCapabilityAvailable({
        openCuaPermissionOnboarding: undefined,
        cuaPermissionOnboardingSupported: true,
      }),
    ).toBe(false);
    expect(isCuaPermissionOnboardingCapabilityAvailable(null)).toBe(false);
  });
});

describe("supportsLocalMacCuaWorkspace", () => {
  it("does not let isMacDesktop=true bypass cuaPermissionOnboardingSupported=false", () => {
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    const tauriMac = {
      openCuaPermissionOnboarding: vi.fn(),
      cuaPermissionOnboardingSupported: false as const,
    };
    // M1 regression: the old `isMacDesktop ?? probe` shortcut rendered unusable permission rows.
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isLocalWorkspace: true,
        platform: tauriMac,
      }),
    ).toBe(false);
    // Even when a host passes no platform flag, the marker wins over the macOS UA.
    expect(
      supportsLocalMacCuaWorkspace({
        isLocalWorkspace: true,
        platform: tauriMac,
      }),
    ).toBe(false);
  });

  it("accepts macOS desktop hosts when onboarding is supported (with or without marker)", () => {
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    const supported = {
      openCuaPermissionOnboarding: vi.fn(),
      cuaPermissionOnboardingSupported: true as const,
    };
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isLocalWorkspace: true,
        platform: supported,
      }),
    ).toBe(true);
    // Upstream Electron preload does not expose the marker; method presence is enough.
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isLocalWorkspace: true,
        platform: { openCuaPermissionOnboarding: vi.fn() },
      }),
    ).toBe(true);
    // Without an explicit flag, fall back to the macOS UA + capability probe.
    expect(
      supportsLocalMacCuaWorkspace({
        isLocalWorkspace: true,
        platform: supported,
      }),
    ).toBe(true);
  });

  it("rejects non-macOS, Windows, remote workspaces and missing onboarding methods", () => {
    const platform = {
      openCuaPermissionOnboarding: vi.fn(),
      cuaPermissionOnboardingSupported: true as const,
    };
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: false,
        isLocalWorkspace: true,
        platform,
      }),
    ).toBe(false);
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isWindowsDesktop: true,
        isLocalWorkspace: true,
        platform,
      }),
    ).toBe(false);
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isLocalWorkspace: false,
        platform,
      }),
    ).toBe(false);
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isLocalWorkspace: true,
        platform: { openCuaPermissionOnboarding: undefined },
      }),
    ).toBe(false);
    expect(
      supportsLocalMacCuaWorkspace({
        isMacDesktop: true,
        isLocalWorkspace: true,
        platform: null,
      }),
    ).toBe(false);
    vi.stubGlobal("navigator", { userAgent: WINDOWS_UA });
    expect(
      supportsLocalMacCuaWorkspace({
        isLocalWorkspace: true,
        platform,
      }),
    ).toBe(false);
  });
});

describe("supportsLocalWindowsCuaEntry", () => {
  it("keeps the Windows desktop entry gate based on executeDesktopCommand", () => {
    vi.stubGlobal("navigator", { userAgent: WINDOWS_UA });
    expect(supportsLocalWindowsCuaEntry({ executeDesktopCommand: vi.fn() })).toBe(true);
    expect(supportsLocalWindowsCuaEntry(null)).toBe(false);
    vi.stubGlobal("navigator", { userAgent: MAC_UA });
    expect(supportsLocalWindowsCuaEntry({ executeDesktopCommand: vi.fn() })).toBe(false);
  });
});
