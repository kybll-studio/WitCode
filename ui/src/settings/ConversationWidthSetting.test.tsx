import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => {
  const messages: Record<string, string> = {
    "settings.conversationWidth": "Conversation content width",
    "settings.conversationWidthDescription":
      "Adjust the maximum width of messages and the input box.",
    "settings.conversationWidthValue": "{width} px",
    "settings.conversationWidthReset": "Reset to default",
  };
  return {
    widthPx: 880,
    messages,
    setWidthPx: vi.fn(),
    reset: vi.fn(),
  };
});

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: {
      formatMessage(
        descriptor: { id: string },
        values?: Record<string, string | number>,
      ): string {
        let message = h.messages[descriptor.id] ?? descriptor.id;
        for (const [key, value] of Object.entries(values ?? {})) {
          message = message.replaceAll(`{${key}}`, String(value));
        }
        return message;
      },
    },
    locale: "en-US",
  }),
}));

vi.mock("@/lib/conversationWidthPreferences.js", () => ({
  useConversationContentWidthPx: () => h.widthPx,
  setConversationContentWidthPx: h.setWidthPx,
  resetConversationContentWidthPx: h.reset,
}));

import { ConversationWidthSetting } from "@/settings/ConversationWidthSetting.js";

function resetButtonTag(markup: string): string {
  return markup.match(/<button[^>]*data-testid="conversation-width-reset"[^>]*>/)?.[0] ?? "";
}

describe("ConversationWidthSetting", () => {
  beforeEach(() => {
    h.widthPx = 880;
    h.setWidthPx.mockReset();
    h.reset.mockReset();
  });

  it("renders a range slider with value feedback and a disabled reset at the default width", () => {
    const markup = renderToStaticMarkup(<ConversationWidthSetting />);

    expect(markup).toContain('data-settings-search-id="settings.conversationWidth"');
    expect(markup).toContain("Conversation content width");
    expect(markup).toContain("Adjust the maximum width of messages and the input box.");
    expect(markup).toContain('data-testid="conversation-width-slider"');
    expect(markup).toContain('type="range"');
    expect(markup).toContain('min="600"');
    expect(markup).toContain('max="1280"');
    expect(markup).toContain('step="20"');
    expect(markup).toContain('value="880"');
    expect(markup).toContain('aria-label="Conversation content width"');
    expect(markup).toContain('aria-valuetext="880 px"');
    expect(markup).toContain('data-testid="conversation-width-value"');
    expect(markup).toContain(">880 px<");
    expect(resetButtonTag(markup)).toMatch(/\sdisabled(?:=""|\s|>)/);
    expect(markup).toContain("Reset to default");
  });

  it("shows the persisted custom width and enables reset", () => {
    h.widthPx = 1040;
    const markup = renderToStaticMarkup(<ConversationWidthSetting />);

    expect(markup).toContain('value="1040"');
    expect(markup).toContain('aria-valuetext="1040 px"');
    expect(markup).toContain(">1040 px<");
    expect(resetButtonTag(markup)).not.toMatch(/\sdisabled(?:=""|\s|>)/);
  });
});
