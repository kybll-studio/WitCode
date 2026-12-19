// WitCode-owned regression test (not vendored from upstream): the public share
// projection must keep the turn termination reason so read-only share receivers can
// explain why a turn ended, instead of only seeing the coarse `failed` state.
import { describe, expect, it } from "vitest";
import type { WireConversationRow } from "@witcode/shared/witcode-protocol-v4";

import { buildConversationSharePublicProjection } from "./conversationSharePublicProjection.js";

function headerRow(overrides: Record<string, unknown> = {}): WireConversationRow {
  return {
    rowId: 1,
    turnId: "turn-1",
    entityId: "entity-1",
    productTurnId: "pt-1",
    createdAt: 1000,
    createdAtSeq: 1,
    kind: "turnHeader",
    origin: "userInput",
    state: "failed",
    startedAt: 1000,
    endedAt: 1100,
    ...overrides,
  } as WireConversationRow;
}

function projectTurnHeader(row: WireConversationRow) {
  const projection = buildConversationSharePublicProjection({
    rows: [row],
    selectedProductTurnIds: ["pt-1"],
  });
  const header = projection.rows[0];
  if (header?.kind !== "turnHeader") {
    throw new Error("expected a projected turnHeader row");
  }
  return header;
}

describe("buildConversationSharePublicProjection turnHeader termination fields", () => {
  it("keeps resultType and historyRoundCount", () => {
    const header = projectTurnHeader(
      headerRow({ resultType: "error_max_turns", historyRoundCount: 64 }),
    );
    expect(header.state).toBe("failed");
    expect(header.resultType).toBe("error_max_turns");
    expect(header.historyRoundCount).toBe(64);
  });

  it("omits termination fields for old snapshots that never had them", () => {
    const header = projectTurnHeader(headerRow());
    expect(header.resultType).toBeUndefined();
    expect(header.historyRoundCount).toBeUndefined();
  });
});