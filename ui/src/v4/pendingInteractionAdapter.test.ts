import { describe, expect, it } from "vitest";
import { WITCODE_AUTONOMOUS_MODE_ENABLED } from "@witcode/shared";
import {
  PERMISSION_FULL_ACCESS_OPTION_ID,
  PERMISSION_GUARDED_OPTION_ID,
  type PendingInteraction,
} from "@witcode/shared/witcode-protocol-v4";
import {
  pendingPermissionToLegacyRequest,
  resolvePermissionDialogTargetMode,
} from "./pendingInteractionAdapter.js";

function permissionInteraction(
  payload: Record<string, unknown>,
): PendingInteraction & { payload: Extract<PendingInteraction["payload"], { kind: "permission" }> } {
  return {
    interactionId: "perm-1",
    kind: "permission",
    anchorRowId: null,
    createdAt: 1,
    payload: {
      kind: "permission",
      toolCallId: "tool-1",
      toolName: "Write",
      summary: "Write a file",
      detail: { file_path: "a.txt" },
      options: [
        { optionId: "allow", label: "Allow", kind: "allowOnce" },
        { optionId: "deny", label: "Deny", kind: "deny" },
      ],
      ...payload,
    },
  } as unknown as PendingInteraction & {
    payload: Extract<PendingInteraction["payload"], { kind: "permission" }>;
  };
}

describe("pendingPermissionToLegacyRequest", () => {
  it("hides the autonomous (guarded) option while keeping full-access switch", () => {
    expect(WITCODE_AUTONOMOUS_MODE_ENABLED).toBe(false);
    const request = pendingPermissionToLegacyRequest(
      "session-1",
      permissionInteraction({
        modeSwitch: "choose",
        fullAccessOption: {
          optionId: PERMISSION_FULL_ACCESS_OPTION_ID,
          label: "Full access",
          kind: "custom",
          response: { decision: "allow" },
        },
        options: [
          { optionId: "allow", label: "Allow", kind: "allowOnce" },
          { optionId: "deny", label: "Deny", kind: "deny" },
          {
            optionId: PERMISSION_GUARDED_OPTION_ID,
            label: "Allow and switch to Autonomous mode",
            kind: "custom",
          },
        ],
      }),
    );

    const optionIds = request.options.map((option) => option.optionId);
    expect(optionIds).not.toContain(PERMISSION_GUARDED_OPTION_ID);
    expect(optionIds).toContain(PERMISSION_FULL_ACCESS_OPTION_ID);
    expect(request.options.some((option) => /autonomous|自主/i.test(option.name))).toBe(false);
  });

  it("synthesizes only the full-access switch option for fullAccessOnly requests", () => {
    const request = pendingPermissionToLegacyRequest(
      "session-1",
      permissionInteraction({ modeSwitch: "fullAccessOnly" }),
    );
    const ids = request.options.map((option) => option.optionId);
    expect(ids).toContain(PERMISSION_FULL_ACCESS_OPTION_ID);
    expect(ids).not.toContain(PERMISSION_GUARDED_OPTION_ID);
  });
});

describe("resolvePermissionDialogTargetMode", () => {
  it("never targets guarded while the autonomous entry is hidden", () => {
    expect(
      resolvePermissionDialogTargetMode({
        canPickMode: true,
        pickedMode: "guarded",
      }),
    ).toBe("yolo");
    expect(
      resolvePermissionDialogTargetMode({
        committedMode: "guarded",
        canPickMode: true,
        pickedMode: "guarded",
      }),
    ).toBe("yolo");
    expect(
      resolvePermissionDialogTargetMode({
        committedMode: "yolo",
        canPickMode: true,
        pickedMode: "guarded",
      }),
    ).toBe("yolo");
  });
});
