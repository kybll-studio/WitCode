import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";
import { isBrowserSitePermissionsSupported } from "@/hooks/useBrowserSitePermissions.js";

describe("useBrowserSitePermissions capability probe", () => {
  it("is supported only when all three bridge methods are callable", () => {
    const platform = {
      getEmbeddedBrowserSitePermissions: vi.fn(),
      setEmbeddedBrowserSitePermission: vi.fn(),
      resetEmbeddedBrowserSitePermission: vi.fn(),
    } as unknown as Pick<
      IPlatformService,
      | "getEmbeddedBrowserSitePermissions"
      | "setEmbeddedBrowserSitePermission"
      | "resetEmbeddedBrowserSitePermission"
    >;
    expect(isBrowserSitePermissionsSupported(platform)).toBe(true);
  });

  it("stays unsupported when any method is undefined or not callable", () => {
    const unimplemented = {
      getEmbeddedBrowserSitePermissions: undefined,
      setEmbeddedBrowserSitePermission: undefined,
      resetEmbeddedBrowserSitePermission: undefined,
    };
    expect(isBrowserSitePermissionsSupported(unimplemented)).toBe(false);
    expect(
      isBrowserSitePermissionsSupported({
        getEmbeddedBrowserSitePermissions: vi.fn(),
        setEmbeddedBrowserSitePermission: undefined,
        resetEmbeddedBrowserSitePermission: vi.fn(),
      }),
    ).toBe(false);
    expect(
      isBrowserSitePermissionsSupported({
        getEmbeddedBrowserSitePermissions: true,
        setEmbeddedBrowserSitePermission: vi.fn(),
        resetEmbeddedBrowserSitePermission: vi.fn(),
      }),
    ).toBe(false);
    expect(isBrowserSitePermissionsSupported(null)).toBe(false);
    expect(isBrowserSitePermissionsSupported(undefined)).toBe(false);
  });
});
