import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { ConversationRow, TurnHeaderRow } from "@witcode/shared/witcode-protocol-v4";

import { ConversationShareReadonlyTimeline } from "@/v4/ConversationShareReadonlyTimeline.js";

function failedTurnRows(
  header: Partial<TurnHeaderRow> & Record<string, unknown> = {},
): ConversationRow[] {
  return [
    {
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
      ...header,
    } as ConversationRow,
    {
      rowId: 2,
      turnId: "turn-1",
      entityId: "entity-2",
      productTurnId: "pt-1",
      createdAt: 1001,
      createdAtSeq: 2,
      kind: "assistantText",
      text: "done",
      state: "complete",
    } as ConversationRow,
  ];
}

function renderShareTimeline(rows: ConversationRow[]): string {
  return renderToStaticMarkup(
    <ConversationShareReadonlyTimeline rows={rows} locale="en-US" />,
  );
}

describe("ConversationShareReadonlyTimeline turn termination notice", () => {
  it("renders the max-turns notice with the authoritative round count", () => {
    const markup = renderShareTimeline(
      failedTurnRows({ resultType: "error_max_turns", historyRoundCount: 64 }),
    );
    expect(markup).toContain('data-turn-termination="maxTurns"');
    expect(markup).toContain("64");
  });

  it("renders the generic failure notice for other abnormal endings", () => {
    const markup = renderShareTimeline(
      failedTurnRows({ resultType: "error_during_execution" }),
    );
    expect(markup).toContain('data-turn-termination="failed"');
  });

  it("does not render a notice for completed turns", () => {
    const markup = renderShareTimeline(
      failedTurnRows({ state: "completedSuccess", resultType: "success" }),
    );
    expect(markup).not.toContain("data-turn-termination");
  });
});