import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { ConversationRowRenderContext } from "@/v4/conversationRowContext.js";

const h = vi.hoisted(() => ({
  widthPx: 880,
}));

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: { formatMessage: (descriptor: { id: string }) => descriptor.id },
    locale: "en-US",
  }),
}));

vi.mock("@/lib/conversationWidthPreferences.js", () => ({
  useConversationContentWidthPx: () => h.widthPx,
}));

import {
  CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME,
  CONVERSATION_TABLE_LEFT_INSET_CLASS_NAME,
} from "@/v4/conversationLayout.js";
import { ConversationTimeline } from "@/v4/ConversationTimeline.js";

function renderTimeline(overrides: { widthPx?: number; centered?: boolean } = {}): string {
  h.widthPx = overrides.widthPx ?? 880;
  return renderToStaticMarkup(
    <ConversationTimeline
      rows={[]}
      totalCount={0}
      sessionKey="test-session"
      rowContext={{ workspacePath: "C:/workspace" } as ConversationRowRenderContext}
      centerEmptyStateWithDock={overrides.centered ?? false}
      emptyState={<div data-testid="empty-state">empty</div>}
      headerSlot={<div data-testid="header-slot">header</div>}
      bottomDock={<div data-testid="bottom-dock">composer</div>}
    />,
  );
}

function contentColumnTags(markup: string): string[] {
  return (
    markup.match(
      /<div[^>]*data-v4-timeline-content-column="true"[^>]*>|<div[^>]*data-v4-composer-dock-content="true"[^>]*>/g,
    ) ?? []
  );
}

describe("ConversationTimeline conversation content width", () => {
  it("writes the configured width into the timeline root CSS variable", () => {
    const markup = renderTimeline({ widthPx: 1040 });
    expect(markup).toContain("--conversation-content-width:1040px");
  });

  it("gives header, virtual history and composer dock the same capped column style", () => {
    const markup = renderTimeline({ widthPx: 1040, centered: true });
    const columns = contentColumnTags(markup);
    expect(columns.length).toBeGreaterThanOrEqual(3);
    for (const tag of columns) {
      expect(tag).toContain(
        "max-width:var(--conversation-content-width, 880px)",
      );
    }
    const historyColumn = columns.find((tag) => tag.includes("data-v4-timeline-virtual-history"));
    expect(historyColumn).toContain("data-v4-timeline-content-column");
    expect(historyColumn).not.toContain("max-w-2xl");
    expect(historyColumn).not.toContain("max-w-6xl");
  });

  it("uses the same stable horizontal frame and rail reservation in centered and message layouts", () => {
    for (const centered of [true, false]) {
      const markup = renderTimeline({ widthPx: 880, centered });
      expect(markup).toContain(CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME);
      expect(markup).toContain(CONVERSATION_TABLE_LEFT_INSET_CLASS_NAME);
    }
  });

  it("keeps content columns identical between draft-centered and message layouts", () => {
    const centeredColumns = contentColumnTags(renderTimeline({ widthPx: 880, centered: true }));
    const messageColumns = contentColumnTags(renderTimeline({ widthPx: 880, centered: false }));
    expect(messageColumns.length).toBeGreaterThanOrEqual(3);
    for (const tag of [...centeredColumns, ...messageColumns]) {
      expect(tag).not.toContain("mx-6");
      expect(tag).not.toContain("max-w-2xl");
      expect(tag).not.toContain("max-w-6xl");
    }
  });
});
