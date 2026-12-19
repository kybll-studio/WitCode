import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: {
      formatMessage: (descriptor: { id: string }, values?: Record<string, string | number>) =>
        values
          ? Object.entries(values).reduce(
              (message, [key, value]) => message.replaceAll(`{${key}}`, String(value)),
              descriptor.id,
            )
          : descriptor.id,
    },
    locale: "zh-CN",
  }),
}));

import { Reasoning, ReasoningTrigger } from "./reasoning.js";

function renderTrigger(streamingText: string, isStreaming = true): string {
  return renderToStaticMarkup(
    <Reasoning isStreaming={isStreaming}>
      <ReasoningTrigger streamingText={streamingText} />
    </Reasoning>,
  );
}

function countMatches(text: string, pattern: RegExp): number {
  return [...text.matchAll(pattern)].length;
}

describe("ReasoningTrigger streaming summary single-layer rendering", () => {
  // 回归：旧实现把流式摘要交给 QueuedSummaryContent 的 AnimatePresence popLayout 滚动队列。
  // 桌面端 Tauri 的 style CSP nonce 会拦截 popLayout 动态注入的 <style>，换行切换时旧摘要层
  // 留在普通流内与当前层并排（残影/重叠）；队列还会让最新一行滞后最多 800ms 才显示。
  // 修复后思考摘要只渲染唯一当前层：不参与进退场动画，不存在 opacity<1 的退出层。
  it("renders exactly one full-opacity summary layer across same-key token updates", () => {
    const base = "Bicycle rear wheel center (Rx, Ry), front wheel center (Fx, Ry), wheel radius R";
    const updates = [base, `${base} =`, `${base} = 70`];

    for (const streamingText of updates) {
      const markup = renderTrigger(streamingText);

      expect(countMatches(markup, /data-reasoning-streaming-text="true"/gu)).toBe(1);
      expect(countMatches(markup, /data-reasoning-streaming-line="true"/gu)).toBe(1);
      expect(markup).toContain(`>${streamingText}</span>`);
      // 单层静态渲染：没有 motion 退出层、绝对定位弹出层，也没有低透明度内联样式。
      expect(markup).not.toContain("data-motion-pop-id");
      expect(markup).not.toMatch(/\bopacity\s*:\s*0(?:\.\d+)?\b/u);
      expect(markup).not.toMatch(/translateY|translate3d/u);
    }
  });

  it("switches to the new line in place without rendering the previous line beside it", () => {
    const previousLine =
      "- Bicycle rear wheel center (Rx, Ry), front wheel center (Fx, Ry), wheel radius R";
    const currentLine = "- wheel radius R = 70";
    const markup = renderTrigger(`${previousLine}\n${currentLine}`);

    expect(countMatches(markup, /data-reasoning-streaming-text="true"/gu)).toBe(1);
    expect(markup).toContain(`>${currentLine}</span>`);
    expect(markup).not.toContain("Bicycle rear wheel center");
    expect(markup).not.toContain("data-motion-pop-id");
    // 不应残留 AnimatePresence 的进出场包装层或队列延迟标记。
    expect(markup).not.toContain("data-reasoning-streaming-roll");
  });

  it("keeps the single-line viewport and non-shrinking label contract for QA-005", () => {
    const markup = renderTrigger("short thought");

    const viewportTag = markup.match(/<span[^>]*data-reasoning-streaming-line="true"[^>]*>/u)?.[0];
    expect(viewportTag).toBeDefined();
    expect(viewportTag).toContain("overflow-hidden");
    expect(viewportTag).toContain("whitespace-nowrap");
    expect(viewportTag).toContain("flex-1");
    expect(viewportTag).toContain("min-w-0");
    expect(viewportTag).toContain('data-reasoning-streaming-mask="none"');

    const textTag = markup.match(/<span[^>]*data-reasoning-streaming-text="true"[^>]*>/u)?.[0];
    expect(textTag).toBeDefined();
    expect(textTag).toContain("inline-block");
    expect(textTag).toContain("min-w-max");

    const labelTag = markup.match(/<span[^>]*data-reasoning-label="true"[^>]*>/u)?.[0];
    expect(labelTag).toBeDefined();
    expect(labelTag).toContain("shrink-0");
    expect(labelTag).toContain("whitespace-nowrap");
  });

  it("does not render a streaming summary when not streaming or when text has no non-empty line", () => {
    expect(renderTrigger("some thought", false)).not.toContain("data-reasoning-streaming-line");
    expect(renderTrigger("  \n\t\r\n ")).not.toContain("data-reasoning-streaming-line");
  });

  it("renders the text as a direct child of the scroll viewport so selection and copy stay single-source", () => {
    const markup = renderTrigger("first line\nsecond line");
    const viewportMatch = markup.match(
      /<span[^>]*data-reasoning-streaming-line="true"[^>]*>([\s\S]*?)<\/span>\s*<\/span>/u,
    );

    expect(viewportMatch).not.toBeNull();
    const viewportInner = viewportMatch?.[1] ?? "";
    // 视口内只有当前文本 span，没有额外的 QueuedSummaryContent/AnimatePresence 包装。
    expect(countMatches(viewportInner, /data-reasoning-streaming-text="true"/gu)).toBe(1);
    expect(viewportInner).not.toContain("data-motion-pop-id");
    expect(viewportInner).not.toMatch(/\bopacity\s*:/u);
  });
});
