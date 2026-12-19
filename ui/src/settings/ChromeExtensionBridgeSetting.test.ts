import { describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";
import {
  attemptOpenChromeExtensionDirectory,
  isBrowserExtensionsPageOpenAvailable,
  isChromeExtensionBridgeStatusAvailable,
  isChromeExtensionDirectoryOpenAvailable,
} from "@/settings/ChromeExtensionBridgeSetting.js";

describe("ChromeExtensionBridgeSetting capability probes", () => {
  it("hides the bridge row when optional methods are unavailable", () => {
    const platform = {
      getChromeExtensionBridgeStatus: undefined,
      openChromeExtensionDirectory: undefined,
      openBrowserExtensionsPage: undefined,
    } as unknown as Pick<
      IPlatformService,
      | "getChromeExtensionBridgeStatus"
      | "openChromeExtensionDirectory"
      | "openBrowserExtensionsPage"
    >;
    expect(isChromeExtensionBridgeStatusAvailable(platform)).toBe(false);
    expect(isChromeExtensionDirectoryOpenAvailable(platform)).toBe(false);
    expect(isBrowserExtensionsPageOpenAvailable(platform)).toBe(false);

    expect(isChromeExtensionBridgeStatusAvailable({ getChromeExtensionBridgeStatus: vi.fn() })).toBe(
      true,
    );
    expect(isChromeExtensionDirectoryOpenAvailable({ openChromeExtensionDirectory: vi.fn() })).toBe(
      true,
    );
    expect(isBrowserExtensionsPageOpenAvailable({ openBrowserExtensionsPage: vi.fn() })).toBe(true);
    expect(
      isChromeExtensionDirectoryOpenAvailable({
        openChromeExtensionDirectory: true,
      } as unknown as Pick<IPlatformService, "openChromeExtensionDirectory">),
    ).toBe(false);
  });

  it("converts folder-open failures into a visible outcome instead of rejecting", async () => {
    const unavailable = {
      openChromeExtensionDirectory: undefined,
    } as unknown as Pick<IPlatformService, "openChromeExtensionDirectory">;
    await expect(attemptOpenChromeExtensionDirectory(unavailable)).resolves.toMatchObject({
      ok: false,
      error: expect.stringContaining("unavailable"),
    });

    const configuredError = {
      openChromeExtensionDirectory: vi.fn(async () => ({
        success: false,
        error: "folder_missing",
      })),
    };
    await expect(attemptOpenChromeExtensionDirectory(configuredError)).resolves.toEqual({
      ok: false,
      error: "folder_missing",
    });

    const thrown = new Error("native open failed");
    const throwing = {
      openChromeExtensionDirectory: vi.fn(async () => {
        throw thrown;
      }),
    };
    await expect(attemptOpenChromeExtensionDirectory(throwing)).resolves.toEqual({
      ok: false,
      thrown,
    });

    const working = {
      openChromeExtensionDirectory: vi.fn(async () => ({
        success: true,
        directory: "C:\\ext",
      })),
    };
    await expect(attemptOpenChromeExtensionDirectory(working)).resolves.toEqual({ ok: true });
    expect(working.openChromeExtensionDirectory).toHaveBeenCalledTimes(1);
  });
});
