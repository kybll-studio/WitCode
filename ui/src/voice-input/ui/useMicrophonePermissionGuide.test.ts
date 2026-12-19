import { describe, expect, it, vi } from "vitest";
import { openMicrophoneSettingsWithFeedback } from "./useMicrophonePermissionGuide.js";

describe("openMicrophoneSettingsWithFeedback", () => {
  it("stays silent when the settings page opens", async () => {
    const openSettings = vi.fn(async () => true);
    const notifyUnavailable = vi.fn();
    await expect(
      openMicrophoneSettingsWithFeedback({ openSettings }, "privacy", notifyUnavailable),
    ).resolves.toBe(true);
    expect(openSettings).toHaveBeenCalledWith("privacy");
    expect(notifyUnavailable).not.toHaveBeenCalled();
  });

  it("notifies the user when the bridge honestly returns false", async () => {
    const openSettings = vi.fn(async () => false);
    const notifyUnavailable = vi.fn();
    await expect(
      openMicrophoneSettingsWithFeedback({ openSettings }, "sound", notifyUnavailable),
    ).resolves.toBe(false);
    expect(openSettings).toHaveBeenCalledWith("sound");
    expect(notifyUnavailable).toHaveBeenCalledTimes(1);
  });

  it("notifies the user when the bridge rejects or is missing", async () => {
    const notifyRejected = vi.fn();
    await expect(
      openMicrophoneSettingsWithFeedback(
        {
          openSettings: async () => {
            throw new Error("bridge failed");
          },
        },
        "privacy",
        notifyRejected,
      ),
    ).resolves.toBe(false);
    expect(notifyRejected).toHaveBeenCalledTimes(1);

    const notifyMissing = vi.fn();
    await expect(
      openMicrophoneSettingsWithFeedback(null, "privacy", notifyMissing),
    ).resolves.toBe(false);
    expect(notifyMissing).toHaveBeenCalledTimes(1);
  });
});
