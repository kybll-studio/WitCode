import { describe, expect, it } from "vitest";
import {
  getReasoningSummaryMaskStyle,
  isReasoningSummaryOverflowing,
  resolveReasoningStreamingSummary,
  resolveReasoningSummaryScrollLeft,
  scrollReasoningSummaryToEnd,
} from "./reasoning.js";

type ViewportMetrics = {
  clientWidth: number;
  scrollLeft: number;
  scrollWidth: number;
};

function createViewport(metrics: Partial<ViewportMetrics> = {}): ViewportMetrics {
  return { clientWidth: 300, scrollLeft: 0, scrollWidth: 300, ...metrics };
}

describe("reasoning streaming summary scroll sync", () => {
  it("keeps scrollLeft at 0 when the summary fits in one line", () => {
    const viewport = createViewport({ clientWidth: 300, scrollLeft: 120, scrollWidth: 280 });

    expect(isReasoningSummaryOverflowing(viewport)).toBe(false);
    scrollReasoningSummaryToEnd(viewport);

    // 不溢出时绝不能让旧偏移或 scrollWidth 留在视口里，否则会先露出左侧空白再弹回。
    expect(viewport.scrollLeft).toBe(0);
  });

  it("treats widths within 1px as non-overflowing", () => {
    const viewport = createViewport({ clientWidth: 300, scrollLeft: 40, scrollWidth: 301 });

    scrollReasoningSummaryToEnd(viewport);

    expect(viewport.scrollLeft).toBe(0);
  });

  it("scrolls overflowing content to the exact end", () => {
    const viewport = createViewport({ clientWidth: 300, scrollLeft: 0, scrollWidth: 500 });

    scrollReasoningSummaryToEnd(viewport);

    // maxScrollLeft = scrollWidth - clientWidth；写 scrollWidth 会越界并触发浏览器钳制。
    expect(viewport.scrollLeft).toBe(200);
  });

  it("resets a stale scrollLeft when streamed content shrinks back to one line", () => {
    const viewport = createViewport({ clientWidth: 300, scrollLeft: 200, scrollWidth: 300 });

    expect(resolveReasoningSummaryScrollLeft(viewport)).toBe(0);
    scrollReasoningSummaryToEnd(viewport);

    expect(viewport.scrollLeft).toBe(0);
  });

  it("resolves 0 for non-overflowing and maxScrollLeft for overflowing metrics", () => {
    expect(resolveReasoningSummaryScrollLeft({ clientWidth: 320, scrollWidth: 319 })).toBe(0);
    expect(resolveReasoningSummaryScrollLeft({ clientWidth: 320, scrollWidth: 800 })).toBe(480);
  });

  it("never scrolls when the viewport has no laid-out width yet", () => {
    // 首帧/hidden 容器 clientWidth=0 时，scrollWidth 仍可能有值；此时写偏移只会留下空白。
    const viewport = createViewport({ clientWidth: 0, scrollLeft: 480, scrollWidth: 800 });

    expect(isReasoningSummaryOverflowing(viewport)).toBe(false);
    expect(resolveReasoningSummaryScrollLeft(viewport)).toBe(0);
    scrollReasoningSummaryToEnd(viewport);
    expect(viewport.scrollLeft).toBe(0);
    expect(getReasoningSummaryMaskStyle(isReasoningSummaryOverflowing(viewport))).toBeUndefined();
  });

  it("uses the exact max scroll distance for minimal overflow", () => {
    const viewport = createViewport({ clientWidth: 300, scrollLeft: 0, scrollWidth: 302 });

    expect(isReasoningSummaryOverflowing(viewport)).toBe(true);
    expect(resolveReasoningSummaryScrollLeft(viewport)).toBe(2);
    expect(getReasoningSummaryMaskStyle(true)).toBeDefined();
  });

  it("keeps the end offset bounded by maxScrollLeft across streaming growth", () => {
    let scrollWidth = 301;
    for (let index = 0; index < 50; index += 1) {
      const metrics = { clientWidth: 300, scrollWidth };
      const target = resolveReasoningSummaryScrollLeft(metrics);
      expect(target).toBeGreaterThanOrEqual(0);
      expect(target).toBeLessThanOrEqual(metrics.scrollWidth - metrics.clientWidth);
      expect(target).toBe(scrollWidth > 301 ? scrollWidth - 300 : 0);
      scrollWidth += 7;
    }
  });
});

describe("resolveReasoningStreamingSummary", () => {
  it("returns null for empty or whitespace-only streaming text", () => {
    expect(resolveReasoningStreamingSummary("")).toBeNull();
    expect(resolveReasoningStreamingSummary("  \n\t\r\n ")).toBeNull();
  });

  it("keeps the last non-empty trimmed line even under one line of text", () => {
    // 未超过一行的短摘要同样走单行视口，滚动逻辑必须保持 scrollLeft=0。
    expect(resolveReasoningStreamingSummary("short thought")).toEqual({
      key: "0",
      text: "short thought",
    });
    expect(resolveReasoningStreamingSummary("first\r\n  second  \r\n")).toEqual({
      key: "1",
      text: "second",
    });
  });
});