import { beforeEach, describe, expect, it, vi } from "vitest";
import type { IPlatformService, UpdateStatePayload } from "@witcode/shared";

const toastMock = vi.hoisted(() => vi.fn());
vi.mock("@/components/ui/toast.js", () => ({ toast: toastMock }));

import {
  UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
  deriveUpdateStatusViewModel,
  fetchUpdateStatusSnapshot,
  isSupportedUpdateReleaseNotesUrl,
  openUpdateReleaseNotesExternalUrl,
  resolveUpdateStatusIdleState,
  shouldCloseUpdateDialogOnEmptyState,
  shouldCloseUpdateWindowOnKeyDown,
} from "@/updateStatusModel.js";

const idleState: UpdateStatePayload = { kind: "idle", enabled: false };
const checkingState: UpdateStatePayload = { kind: "checking", enabled: true };
const availableState: UpdateStatePayload = {
  kind: "update-available",
  enabled: true,
  version: "4.3.0",
};
const downloadingState: UpdateStatePayload = {
  kind: "download-progress",
  enabled: true,
  progress: "42%",
};
const downloadedState: UpdateStatePayload = {
  kind: "update-downloaded",
  enabled: true,
  version: "4.3.0",
};

beforeEach(() => {
  toastMock.mockReset();
});

describe("update status view model", () => {
  it("derives display versions for update states and keeps idle/checking empty", () => {
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: null, updateState: idleState })
        .displayVersion,
    ).toBeNull();
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: null, updateState: checkingState })
        .displayVersion,
    ).toBeNull();
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: null, updateState: availableState }),
    ).toMatchObject({ displayVersion: "4.3.0", dialogPhase: "before-download" });
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: null, updateState: downloadingState }),
    ).toMatchObject({ displayVersion: "…", dialogPhase: "downloading" });
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: null, updateState: downloadedState }),
    ).toMatchObject({ displayVersion: "4.3.0", dialogPhase: "downloaded" });
    // Legacy ready version only fills in until a new state has been synced.
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: "4.2.1", updateState: null })
        .displayVersion,
    ).toBe("4.2.1");
    expect(
      deriveUpdateStatusViewModel({ legacyReadyVersion: "4.2.1", updateState: idleState })
        .displayVersion,
    ).toBeNull();
  });
});

describe("standalone update window idle state", () => {
  it("distinguishes not-loaded, failed, checking and no-update states", () => {
    expect(resolveUpdateStatusIdleState({ updateState: null, statusUnavailable: false })).toBe(
      "loading",
    );
    expect(resolveUpdateStatusIdleState({ updateState: null, statusUnavailable: true })).toBe(
      "unavailable",
    );
    expect(resolveUpdateStatusIdleState({ updateState: checkingState, statusUnavailable: false })).toBe(
      "checking",
    );
    expect(resolveUpdateStatusIdleState({ updateState: idleState, statusUnavailable: false })).toBe(
      "no-update",
    );
    expect(
      resolveUpdateStatusIdleState({ updateState: availableState, statusUnavailable: false }),
    ).toBeNull();
    expect(
      resolveUpdateStatusIdleState({ updateState: downloadingState, statusUnavailable: false }),
    ).toBeNull();
    expect(
      resolveUpdateStatusIdleState({ updateState: downloadedState, statusUnavailable: false }),
    ).toBeNull();
  });

  it("never self-closes the standalone window when no version is displayed", () => {
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: null,
        updateState: idleState,
        mode: "window",
      }),
    ).toBe(false);
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: null,
        updateState: checkingState,
        mode: "window",
      }),
    ).toBe(false);
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: null,
        updateState: null,
        mode: "window",
      }),
    ).toBe(false);
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: "4.3.0",
        updateState: availableState,
        mode: "window",
      }),
    ).toBe(false);
  });

  it("keeps the in-app dialog auto-close semantics for empty states only", () => {
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: null,
        updateState: idleState,
        mode: "dialog",
      }),
    ).toBe(true);
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: null,
        updateState: null,
        mode: "dialog",
      }),
    ).toBe(false);
    expect(
      shouldCloseUpdateDialogOnEmptyState({
        displayVersion: "4.3.0",
        updateState: availableState,
        mode: "dialog",
      }),
    ).toBe(false);
  });

  it("closes on Escape unless a confirmation dialog or in-flight action owns it", () => {
    expect(shouldCloseUpdateWindowOnKeyDown({ key: "Escape" })).toBe(true);
    expect(shouldCloseUpdateWindowOnKeyDown({ key: "Escape", confirmationOpen: true })).toBe(
      false,
    );
    expect(shouldCloseUpdateWindowOnKeyDown({ key: "Escape", actionPending: true })).toBe(false);
    expect(shouldCloseUpdateWindowOnKeyDown({ key: "Escape", defaultPrevented: true })).toBe(
      false,
    );
    expect(shouldCloseUpdateWindowOnKeyDown({ key: "Escape", isComposing: true })).toBe(false);
    expect(shouldCloseUpdateWindowOnKeyDown({ key: "Enter" })).toBe(false);
  });
});

describe("shared release notes external URL guard", () => {
  it("accepts only absolute http/https URLs", () => {
    expect(isSupportedUpdateReleaseNotesUrl("https://example.com/notes")).toBe(true);
    expect(isSupportedUpdateReleaseNotesUrl("http://localhost:3000/release")).toBe(true);
    expect(isSupportedUpdateReleaseNotesUrl("http://")).toBe(false);
    expect(isSupportedUpdateReleaseNotesUrl("javascript:alert(1)")).toBe(false);
    expect(isSupportedUpdateReleaseNotesUrl("file:///C:/Windows/System32/calc.exe")).toBe(false);
    expect(isSupportedUpdateReleaseNotesUrl("mailto:dev@example.com")).toBe(false);
    expect(isSupportedUpdateReleaseNotesUrl("/relative/path")).toBe(false);
    expect(isSupportedUpdateReleaseNotesUrl("not a url")).toBe(false);
  });

  it("opens supported URLs through the platform bridge without a toast", () => {
    const openExternal = vi.fn();
    const platform = { openExternal } as unknown as Pick<IPlatformService, "openExternal">;
    const intl = { formatMessage: vi.fn(() => "localized failure") };

    expect(
      openUpdateReleaseNotesExternalUrl({
        url: "https://example.com/notes",
        platform,
        intl,
      }),
    ).toBe(true);
    expect(openExternal).toHaveBeenCalledWith("https://example.com/notes");
    expect(toastMock).not.toHaveBeenCalled();
    expect(intl.formatMessage).not.toHaveBeenCalled();
  });

  it("rejects unsupported schemes with a deduped warning toast instead of openExternal", () => {
    const openExternal = vi.fn();
    const platform = { openExternal } as unknown as Pick<IPlatformService, "openExternal">;
    const intl = {
      formatMessage: vi.fn(({ id }: { id: string }) =>
        id === "updateReady.openExternalFailed" ? "仅支持 http/https 地址" : id,
      ),
    };

    for (const url of [
      "javascript:alert(1)",
      "file:///C:/Windows/System32/calc.exe",
      "mailto:dev@example.com",
      "/relative/path",
    ]) {
      expect(openUpdateReleaseNotesExternalUrl({ url, platform, intl })).toBe(false);
    }

    expect(openExternal).not.toHaveBeenCalled();
    expect(toastMock).toHaveBeenCalledTimes(4);
    expect(toastMock).toHaveBeenLastCalledWith("仅支持 http/https 地址", {
      variant: "warning",
      dedupeKey: UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY,
    });
    expect(UPDATE_RELEASE_NOTES_LINK_DEDUPE_KEY).toBe("update-release-notes-link");
  });
});

describe("standalone update window snapshot fetch", () => {
  it("returns the payload when getUpdateState resolves", async () => {
    const platform = {
      getUpdateState: vi.fn(async () => idleState),
    } as unknown as Pick<IPlatformService, "getUpdateState">;
    await expect(fetchUpdateStatusSnapshot(platform)).resolves.toEqual({
      ok: true,
      payload: idleState,
    });
  });

  it("reports a missing bridge method as unavailable", async () => {
    await expect(fetchUpdateStatusSnapshot({})).resolves.toEqual({
      ok: false,
      error: "getUpdateState is unavailable",
    });
  });

  it("converts rejections into bounded error messages", async () => {
    const rejecting = (error: unknown) =>
      ({
        getUpdateState: vi.fn(async () => {
          throw error;
        }),
      }) as unknown as Pick<IPlatformService, "getUpdateState">;

    await expect(fetchUpdateStatusSnapshot(rejecting(new Error("bridge down")))).resolves.toEqual({
      ok: false,
      error: "bridge down",
    });
    await expect(fetchUpdateStatusSnapshot(rejecting("boom"))).resolves.toEqual({
      ok: false,
      error: "boom",
    });
    await expect(fetchUpdateStatusSnapshot(rejecting(new Error("   ")))).resolves.toEqual({
      ok: false,
      error: "unknown error",
    });
  });

  it("rejects malformed payloads instead of treating them as loaded state", async () => {
    for (const payload of [null, undefined, "idle", {}, { kind: 42 }]) {
      const platform = {
        getUpdateState: vi.fn(async () => payload),
      } as unknown as Pick<IPlatformService, "getUpdateState">;
      await expect(fetchUpdateStatusSnapshot(platform)).resolves.toEqual({
        ok: false,
        error: "invalid update state payload",
      });
    }
  });
});
