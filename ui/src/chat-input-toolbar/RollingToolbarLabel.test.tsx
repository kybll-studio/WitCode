import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { RollingToolbarLabel } from "./RollingToolbarLabel.js";
import { ComposerTriggerTransition } from "./ComposerTriggerTransition.js";

// 回归：旧实现用 AnimatePresence popLayout + y/opacity 翻滚，进出两层文字叠在一起且
// 容器宽度瞬时塌陷，切换模型名/思考强度/模式时出现闪烁。修复后标签必须直接渲染为
// 单一静态行，不带初始位移/透明动画样式，也不重复渲染旧文案。
function expectNoMotionArtifacts(html: string) {
  expect(html).not.toMatch(/opacity:\s*0(?:[;".]|$)/u);
  expect(html).not.toMatch(/(?:translateY|translate3d|rotateX)/u);
  expect(html).not.toContain("0.75em");
}

describe("RollingToolbarLabel", () => {
  it("renders the label as a single static span without enter/exit motion styles", () => {
    const html = renderToStaticMarkup(<RollingToolbarLabel label="GPT-5 Codex" />);

    expect(html).toContain(">GPT-5 Codex</span>");
    // 文本节点只出现一次（title 属性上的同名文案不算第二层渲染）。
    expect(html.match(/>GPT-5 Codex</gu)).toHaveLength(1);
    expectNoMotionArtifacts(html);
  });

  it("renders prefix/value content atomically without extra animated layers", () => {
    const html = renderToStaticMarkup(
      <RollingToolbarLabel
        label="OpenAI/GPT-5"
        prefix="OpenAI/"
        prefixClassName="text-foreground-subtle"
        value="GPT-5"
      />,
    );

    expect(html).toContain(">OpenAI/</span>");
    expect(html).toContain(">GPT-5</span>");
    expect(html.match(/>GPT-5</gu)).toHaveLength(1);
    expectNoMotionArtifacts(html);
  });
});

describe("ComposerTriggerTransition", () => {
  it("switches between closed and open frames in place without motion styles", () => {
    const closed = renderToStaticMarkup(
      <ComposerTriggerTransition open={false}>
        <span>GPT-5</span>
      </ComposerTriggerTransition>,
    );
    const open = renderToStaticMarkup(
      <ComposerTriggerTransition open={true}>
        <span>Select model</span>
      </ComposerTriggerTransition>,
    );

    expect(closed).toContain('data-composer-trigger-frame="closed"');
    expect(closed).toContain("GPT-5");
    expect(closed).not.toContain("Select model");
    expect(open).toContain('data-composer-trigger-frame="open"');
    expect(open).toContain("Select model");
    expect(open).not.toContain("GPT-5");
    expect(closed.match(/data-composer-trigger-frame=/gu)).toHaveLength(1);
    expect(open.match(/data-composer-trigger-frame=/gu)).toHaveLength(1);
    expectNoMotionArtifacts(closed);
    expectNoMotionArtifacts(open);
  });
});
