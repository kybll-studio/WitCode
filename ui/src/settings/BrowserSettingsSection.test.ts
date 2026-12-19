import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";
import { isNativeBrowserDataActionsAvailable } from "@/settings/BrowserSettingsSection.js";

describe("BrowserSettingsSection native browser data capability probe", () => {
  it("requires desktop and both callable bridge methods", () => {
    const platform = {
      importChromeBrowserData: vi.fn(),
      clearEmbeddedBrowserData: vi.fn(),
    } as unknown as Pick<IPlatformService, "importChromeBrowserData" | "clearEmbeddedBrowserData">;
    expect(isNativeBrowserDataActionsAvailable(platform, true)).toBe(true);
    expect(isNativeBrowserDataActionsAvailable(platform, false)).toBe(false);
  });

  it("keeps actions disabled when unimplemented methods are undefined", () => {
    const unimplemented = {
      importChromeBrowserData: undefined,
      clearEmbeddedBrowserData: undefined,
    } as unknown as Pick<IPlatformService, "importChromeBrowserData" | "clearEmbeddedBrowserData">;
    expect(isNativeBrowserDataActionsAvailable(unimplemented, true)).toBe(false);
    expect(
      isNativeBrowserDataActionsAvailable({ importChromeBrowserData: vi.fn() }, true),
    ).toBe(false);
    expect(
      isNativeBrowserDataActionsAvailable({ clearEmbeddedBrowserData: vi.fn() }, true),
    ).toBe(false);
    expect(isNativeBrowserDataActionsAvailable(null, true)).toBe(false);
    expect(
      isNativeBrowserDataActionsAvailable(
        {
          importChromeBrowserData: true,
          clearEmbeddedBrowserData: true,
        } as unknown as Pick<
          IPlatformService,
          "importChromeBrowserData" | "clearEmbeddedBrowserData"
        >,
        true,
      ),
    ).toBe(false);
  });
});
