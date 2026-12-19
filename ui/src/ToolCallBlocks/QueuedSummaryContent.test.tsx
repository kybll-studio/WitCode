import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import {
  QueuedSummaryContent,
  resolveMotionStyleNonce,
  resolveQueuedSummaryPlaybackQueue,
  shouldAnimateQueuedSummaryContent,
  SUMMARY_ROLL_HOLD_MS,
  SUMMARY_ROLL_TOTAL_MS,
  SUMMARY_ROLL_TRANSITION_MS,
} from "./QueuedSummaryContent.js";

describe("resolveMotionStyleNonce", () => {
  // 回归：桌面端 Tauri 会给 index.html 的 <style> 注入 CSP nonce，并按 CSP3 使 'unsafe-inline'
  // 失效；motion AnimatePresence popLayout 动态创建的定位 <style> 若不带 nonce 会被拦截，
  // 退出层留在流内与新摘要并排。这里读取文档已有 nonce 交给 MotionConfig。
  it("returns the first non-empty style nonce in the document", () => {
    const doc = {
      querySelectorAll: (selector: string) => {
        expect(selector).toBe("style");
        return [{ nonce: "" }, { nonce: "  abc123  " }, { nonce: "later" }];
      },
    } as unknown as Document;

    expect(resolveMotionStyleNonce(doc)).toBe("abc123");
  });

  it("returns undefined when the document is unavailable or has no nonced style", () => {
    expect(resolveMotionStyleNonce(undefined)).toBeUndefined();
    expect(resolveMotionStyleNonce(null)).toBeUndefined();

    const doc = {
      querySelectorAll: () => [{ nonce: "" }, { nonce: "   " }],
    } as unknown as Document;
    expect(resolveMotionStyleNonce(doc)).toBeUndefined();
  });
});

describe("QueuedSummaryContent", () => {
  it("keeps the static path free of motion wrappers when animation is disabled", () => {
    const markup = renderToStaticMarkup(
      <QueuedSummaryContent
        contentKey="tool:1"
        contentRefreshVersion="v1"
        primaryText={<span>Read file A</span>}
        secondaryText={<span>details</span>}
        trailingText={<span>+1</span>}
        enabled={true}
        disableAnimation={true}
      />,
    );

    expect(markup).toContain("Read file A");
    expect(markup).toContain("details");
    expect(markup).toContain("+1");
    expect(markup).not.toContain('data-motion-pop-id');
    expect(markup).not.toMatch(/\bopacity\s*:/u);
  });

  it("keeps the animated roll path as the default for tool summaries and renders the initial content when enabled", () => {
    const markup = renderToStaticMarkup(
      <QueuedSummaryContent
        contentKey="tool:1"
        contentRefreshVersion="v1"
        primaryText={<span>Read file A</span>}
        trailingText={<span>+1</span>}
        enabled={true}
      />,
    );

    expect(markup).toContain("relative inline-flex");
    expect(markup).toContain("Read file A");
    expect(markup).toContain("+1");
    // 初始帧不播放入场动画：内容直接可见（不会出现 SSR/首帧 opacity:0 隐藏层）。
    expect(markup).not.toMatch(/\bopacity\s*:\s*0(?:\.\d+)?\b/u);
  });

  it("preserves queue timing constants and drift skipping semantics", () => {
    expect(SUMMARY_ROLL_TRANSITION_MS).toBe(300);
    expect(SUMMARY_ROLL_HOLD_MS).toBe(500);
    expect(SUMMARY_ROLL_TOTAL_MS).toBe(800);

    const queued = ["first", "second", "third"];
    expect(resolveQueuedSummaryPlaybackQueue(queued, 0)).toEqual(queued);
    // 主线程卡顿超过 250ms 时跳过积压队列，只播最后一条。
    expect(resolveQueuedSummaryPlaybackQueue(queued, 250)).toEqual(queued);
    expect(resolveQueuedSummaryPlaybackQueue(queued, 251)).toEqual(["third"]);
    expect(resolveQueuedSummaryPlaybackQueue(["only"], 10_000)).toEqual(["only"]);
  });

  it("keeps animation enablement rules unchanged", () => {
    expect(
      shouldAnimateQueuedSummaryContent({ enabled: true, reducedMotion: false }),
    ).toBe(true);
    expect(
      shouldAnimateQueuedSummaryContent({
        enabled: true,
        disableAnimation: true,
        reducedMotion: false,
      }),
    ).toBe(false);
    expect(
      shouldAnimateQueuedSummaryContent({ enabled: false, reducedMotion: false }),
    ).toBe(false);
    expect(
      shouldAnimateQueuedSummaryContent({ enabled: true, reducedMotion: true }),
    ).toBe(false);
  });
});
