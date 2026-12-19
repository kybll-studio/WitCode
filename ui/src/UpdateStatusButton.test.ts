import { beforeEach, describe, expect, it, vi } from "vitest";
import type { IPlatformService } from "@witcode/shared";

const toastMock = vi.hoisted(() => vi.fn());
vi.mock("@/components/ui/toast.js", () => ({ toast: toastMock }));

import {
  isSupportedReleaseNotesUrl,
  resolveUpdateEntryTarget,
} from "@/UpdateStatusButton.js";
import {
  UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
  openUpdateReleaseNotesExternalUrl,
} from "@/updateStatusModel.js";

describe("UpdateStatusButton update entry fallback", () => {
  it("opens the built-in dialog when openUpdateStatusWindow is unavailable", async () => {
    const platform = {
      openUpdateStatusWindow: undefined,
    } as unknown as Pick<IPlatformService, "openUpdateStatusWindow">;
    await expect(resolveUpdateEntryTarget(platform)).resolves.toBe("dialog");
  });

  it("falls back to the built-in dialog when the native window rejects", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const openUpdateStatusWindow = vi.fn(async (): Promise<void> => {
        throw new Error("UPDATE_STATUS_WINDOW_UNAVAILABLE");
      });
      const platform: Pick<IPlatformService, "openUpdateStatusWindow"> = {
        openUpdateStatusWindow,
      };
      await expect(resolveUpdateEntryTarget(platform)).resolves.toBe("dialog");
      expect(openUpdateStatusWindow).toHaveBeenCalledTimes(1);
      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("falling back to built-in dialog"),
        expect.objectContaining({ message: "UPDATE_STATUS_WINDOW_UNAVAILABLE" }),
      );
    } finally {
      errorSpy.mockRestore();
    }
  });

  it("uses the native window when openUpdateStatusWindow resolves", async () => {
    const openUpdateStatusWindow = vi.fn(async (): Promise<void> => {});
    const platform: Pick<IPlatformService, "openUpdateStatusWindow"> = {
      openUpdateStatusWindow,
    };
    await expect(resolveUpdateEntryTarget(platform)).resolves.toBe("window");
    expect(openUpdateStatusWindow).toHaveBeenCalledTimes(1);
  });
});

describe("release notes external URL guard", () => {
  beforeEach(() => {
    toastMock.mockReset();
  });

  it("accepts only absolute http/https URLs", () => {
    expect(isSupportedReleaseNotesUrl("https://example.com/notes")).toBe(true);
    expect(isSupportedReleaseNotesUrl("http://localhost:3000/release")).toBe(true);
    expect(isSupportedReleaseNotesUrl("http://")).toBe(false);
    expect(isSupportedReleaseNotesUrl("javascript:alert(1)")).toBe(false);
    expect(isSupportedReleaseNotesUrl("file:///C:/Windows/System32/calc.exe")).toBe(false);
    expect(isSupportedReleaseNotesUrl("mailto:dev@example.com")).toBe(false);
    expect(isSupportedReleaseNotesUrl("/relative/path")).toBe(false);
    expect(isSupportedReleaseNotesUrl("not a url")).toBe(false);
  });

  it("uses the shared guard for the button's external link path with deduped toast feedback", () => {
    const openExternal = vi.fn();
    const platform = { openExternal } as unknown as Pick<IPlatformService, "openExternal">;
    const intl = {
      formatMessage: ({ id }: { id: string }) =>
        id === "updateReady.openExternalFailed" ? "only http/https allowed" : id,
    };

    expect(
      openUpdateReleaseNotesExternalUrl({ url: "https://example.com/notes", platform, intl }),
    ).toBe(true);
    expect(openExternal).toHaveBeenCalledWith("https://example.com/notes");
    expect(toastMock).not.toHaveBeenCalled();

    expect(
      openUpdateReleaseNotesExternalUrl({ url: "javascript:alert(1)", platform, intl }),
    ).toBe(false);
    expect(openExternal).toHaveBeenCalledTimes(1);
    expect(toastMock).toHaveBeenCalledWith("only http/https allowed", {
      variant: "warning",
      dedupeKey: UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
    });
  });
});
