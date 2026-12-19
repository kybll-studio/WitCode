import { describe, expect, it } from "vitest";
import {
  CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE,
  CONVERSATION_CONTENT_WIDTH_STEP_PX,
  CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME,
  CONVERSATION_TABLE_LEFT_INSET_CLASS_NAME,
  DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
  MAX_CONVERSATION_CONTENT_WIDTH_PX,
  MIN_CONVERSATION_CONTENT_WIDTH_PX,
  getConversationContentColumnAttributes,
  getConversationContentColumnStyle,
  getConversationContentWidthClassName,
  getConversationContentWidthRootStyle,
  normalizeConversationContentWidthPx,
} from "@/v4/conversationLayout.js";

describe("normalizeConversationContentWidthPx", () => {
  it("falls back to the comfortable default for non-numeric values", () => {
    expect(normalizeConversationContentWidthPx(undefined)).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(normalizeConversationContentWidthPx(Number.NaN)).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(normalizeConversationContentWidthPx("")).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);
    expect(normalizeConversationContentWidthPx("not-a-number")).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
  });

  it("clamps values into the slider range", () => {
    expect(normalizeConversationContentWidthPx(100)).toBe(MIN_CONVERSATION_CONTENT_WIDTH_PX);
    expect(normalizeConversationContentWidthPx(9999)).toBe(MAX_CONVERSATION_CONTENT_WIDTH_PX);
  });

  it("snaps arbitrary numbers to the slider step and accepts numeric strings", () => {
    expect(CONVERSATION_CONTENT_WIDTH_STEP_PX).toBe(20);
    expect(normalizeConversationContentWidthPx(873)).toBe(880);
    expect(normalizeConversationContentWidthPx("1040")).toBe(1040);
    expect(normalizeConversationContentWidthPx(600 + 21 * CONVERSATION_CONTENT_WIDTH_STEP_PX)).toBe(
      1020,
    );
  });
});

describe("getConversationContentWidthClassName", () => {
  it("returns the same content-column class for draft-centered and message states", () => {
    const draft = getConversationContentWidthClassName({ centeredEmptyLayout: true });
    const messages = getConversationContentWidthClassName({ centeredEmptyLayout: false });
    expect(draft).toBe(messages);
    expect(draft).toContain("w-full");
    expect(draft).not.toContain("max-w-2xl");
    expect(draft).not.toContain("max-w-6xl");
  });
});

describe("conversation content column styles", () => {
  it("caps every column by the shared CSS variable with a default fallback", () => {
    const column = getConversationContentColumnAttributes({ centeredEmptyLayout: false });
    const draftColumn = getConversationContentColumnAttributes({ centeredEmptyLayout: true });

    expect(column).toEqual(draftColumn);
    expect(column.style.maxWidth).toBe(
      `var(${CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE}, ${DEFAULT_CONVERSATION_CONTENT_WIDTH_PX}px)`,
    );
    expect(getConversationContentColumnStyle()).toEqual(column.style);
  });

  it("writes the normalized width into the timeline root CSS variable", () => {
    expect(getConversationContentWidthRootStyle(1080)).toEqual({
      [CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE]: "1080px",
    });
    expect(getConversationContentWidthRootStyle(10)).toEqual({
      [CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE]: `${MIN_CONVERSATION_CONTENT_WIDTH_PX}px`,
    });
  });
});

describe("stable conversation horizontal frame", () => {
  it("keeps the desktop rail reservation and table inset independent of query count", () => {
    expect(CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME).toContain("v4-conversation-inset");
    expect(CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME).toContain(
      "@min-[800px]/conversation:mx-6",
    );
    expect(CONVERSATION_STABLE_CONTENT_FRAME_CLASS_NAME).toContain(
      "@min-[800px]/conversation:[--conversation-inset:48px]",
    );
    expect(CONVERSATION_TABLE_LEFT_INSET_CLASS_NAME).toBe(
      "@min-[800px]/conversation:[--markdown-table-layout-left-inset:48px]",
    );
  });
});
