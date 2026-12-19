import { describe, expect, it } from "vitest";
import { resolveTurnTerminationNotice } from "@/v4/turnTerminationModel.js";

const failed = { state: "failed" as const };

describe("resolveTurnTerminationNotice", () => {
  it("maps error_max_turns to a counted max-turns notice", () => {
    expect(
      resolveTurnTerminationNotice({
        ...failed,
        resultType: "error_max_turns",
        historyRoundCount: 8,
      }),
    ).toEqual({
      kind: "maxTurns",
      messageId: "chat.turnTermination.maxTurns",
      count: 8,
    });
  });

  it("falls back to a count-less max-turns notice when the count is missing", () => {
    expect(
      resolveTurnTerminationNotice({ ...failed, resultType: "error_max_turns" }),
    ).toEqual({
      kind: "maxTurns",
      messageId: "chat.turnTermination.maxTurnsUnknown",
    });
  });

  it("maps budget and tool-call limits", () => {
    expect(
      resolveTurnTerminationNotice({ ...failed, resultType: "error_max_budget" }),
    ).toEqual({ kind: "maxBudget", messageId: "chat.turnTermination.maxBudget" });
    expect(
      resolveTurnTerminationNotice({ ...failed, resultType: "error_max_tool_calls" }),
    ).toEqual({
      kind: "maxToolCalls",
      messageId: "chat.turnTermination.maxToolCalls",
    });
  });

  it("maps unknown failures to the generic notice", () => {
    expect(
      resolveTurnTerminationNotice({
        ...failed,
        resultType: "error_during_execution",
      }),
    ).toEqual({ kind: "failed", messageId: "chat.turnTermination.failed" });
    expect(resolveTurnTerminationNotice(failed)).toEqual({
      kind: "failed",
      messageId: "chat.turnTermination.failed",
    });
  });

  it("does not warn for normal completion or user-initiated stop", () => {
    expect(
      resolveTurnTerminationNotice({
        state: "completedSuccess",
        resultType: "success",
      }),
    ).toBeNull();
    expect(
      resolveTurnTerminationNotice({
        state: "completedInterrupted",
        resultType: "cancelled",
      }),
    ).toBeNull();
    expect(
      resolveTurnTerminationNotice({ state: "running", resultType: undefined }),
    ).toBeNull();
    expect(resolveTurnTerminationNotice(undefined)).toBeNull();
  });
});