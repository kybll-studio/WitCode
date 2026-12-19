import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: { formatMessage: (descriptor: { id: string }) => descriptor.id },
    locale: "zh-CN",
  }),
}));

vi.mock("@/hooks/useInterfaceMode.js", () => ({
  useIsOfficeMode: () => false,
}));

import {
  ConversationDraftEmptyState,
  getChatEmptyGreetingMessageId,
  resolveGreetingFontSizePx,
} from "@/v4/ConversationDraftEmptyState.js";

function classTokens(tag: string): string[] {
  const match = tag.match(/\bclass="([^"]*)"/);
  return match ? match[1].split(/\s+/).filter(Boolean) : [];
}

function findOpeningTagWithClasses(markup: string, required: string[]): string {
  for (const match of markup.matchAll(/<[a-z]+[^>]*\bclass="([^"]*)"[^>]*>/g)) {
    const tokens = match[1].split(/\s+/).filter(Boolean);
    if (required.every((token) => tokens.includes(token))) {
      return match[0];
    }
  }
  throw new Error(`找不到同时包含 ${required.join(", ")} 的标签`);
}

function renderEmptyState(props: { compactForRemoteControl?: boolean } = {}): string {
  return renderToStaticMarkup(<ConversationDraftEmptyState {...props} />);
}

describe("ConversationDraftEmptyState 水平居中", () => {
  // 回归：根元素 max-w-2xl（672px）位于铺满内容列（默认 880px）的 w-full 包裹层中，
  // 缺少 mx-auto 时块级元素左对齐，水印与问候语整体相对输入框左移约 104px。
  it("根元素以 mx-auto 在更宽的父容器中保持水平居中", () => {
    const markup = renderEmptyState();
    const rootTag = markup.match(/^<div[^>]*>/)?.[0];
    expect(rootTag).toBeDefined();
    const tokens = classTokens(rootTag!);
    expect(tokens).toContain("w-full");
    expect(tokens).toContain("max-w-2xl");
    expect(tokens).toContain("mx-auto");
  });

  it("远控紧凑模式同样保留 mx-auto 与 max-w-2xl，避免窄屏外再次偏左", () => {
    const markup = renderEmptyState({ compactForRemoteControl: true });
    const rootTag = markup.match(/^<div[^>]*>/)?.[0];
    expect(rootTag).toBeDefined();
    const tokens = classTokens(rootTag!);
    expect(tokens).toContain("max-w-2xl");
    expect(tokens).toContain("mx-auto");

    const greetingTag = markup.match(/<p[^>]*data-v4-draft-greeting="true"[^>]*>/)?.[0];
    expect(greetingTag).toBeDefined();
    expect(classTokens(greetingTag!)).toContain("text-center");
    expect(classTokens(greetingTag!)).toContain("text-xl/[1.2]");
  });

  it("水印相对根元素水平居中，问候语保持 text-center", () => {
    const markup = renderEmptyState();
    const watermarkTag = findOpeningTagWithClasses(markup, [
      "pointer-events-none",
      "-translate-x-1/2",
    ]);
    expect(classTokens(watermarkTag)).toContain("left-1/2");

    const greetingTag = markup.match(/<p[^>]*data-v4-draft-greeting="true"[^>]*>/)?.[0];
    expect(greetingTag).toBeDefined();
    expect(classTokens(greetingTag!)).toContain("text-center");
  });
});

describe("getChatEmptyGreetingMessageId", () => {
  it("按 5/9/12/14/18/23 点边界切换问候语", () => {
    const hour = (value: number) => new Date(2026, 0, 1, value, 0, 0);

    expect(getChatEmptyGreetingMessageId(hour(4))).toBe("chat.empty.greeting.lateNight");
    expect(getChatEmptyGreetingMessageId(hour(5))).toBe("chat.empty.greeting.morningEarly");
    expect(getChatEmptyGreetingMessageId(hour(8))).toBe("chat.empty.greeting.morningEarly");
    expect(getChatEmptyGreetingMessageId(hour(9))).toBe("chat.empty.greeting.morning");
    expect(getChatEmptyGreetingMessageId(hour(11))).toBe("chat.empty.greeting.morning");
    expect(getChatEmptyGreetingMessageId(hour(12))).toBe("chat.empty.greeting.noon");
    expect(getChatEmptyGreetingMessageId(hour(13))).toBe("chat.empty.greeting.noon");
    expect(getChatEmptyGreetingMessageId(hour(14))).toBe("chat.empty.greeting.afternoon");
    expect(getChatEmptyGreetingMessageId(hour(17))).toBe("chat.empty.greeting.afternoon");
    expect(getChatEmptyGreetingMessageId(hour(18))).toBe("chat.empty.greeting.evening");
    expect(getChatEmptyGreetingMessageId(hour(22))).toBe("chat.empty.greeting.evening");
    expect(getChatEmptyGreetingMessageId(hour(23))).toBe("chat.empty.greeting.lateNight");
  });
});

describe("resolveGreetingFontSizePx", () => {
  it("远控紧凑模式固定 20px", () => {
    expect(
      resolveGreetingFontSizePx({
        availableWidthPx: 800,
        naturalTextWidthPx: 400,
        compactForRemoteControl: true,
      }),
    ).toBe(20);
  });

  it("宽度充足或测量无效时使用 30px", () => {
    expect(resolveGreetingFontSizePx({ availableWidthPx: 800, naturalTextWidthPx: 400 })).toBe(30);
    expect(resolveGreetingFontSizePx({ availableWidthPx: Number.NaN, naturalTextWidthPx: 400 })).toBe(
      30,
    );
    expect(resolveGreetingFontSizePx({ availableWidthPx: 0, naturalTextWidthPx: 400 })).toBe(30);
  });

  it("宽度不足时按比例缩小并夹在 20–30px 之间", () => {
    expect(resolveGreetingFontSizePx({ availableWidthPx: 500, naturalTextWidthPx: 600 })).toBe(25);
    expect(resolveGreetingFontSizePx({ availableWidthPx: 400, naturalTextWidthPx: 600 })).toBe(20);
    expect(resolveGreetingFontSizePx({ availableWidthPx: 599, naturalTextWidthPx: 600 })).toBe(29);
  });
});
