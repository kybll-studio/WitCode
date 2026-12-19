import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({
    intl: { formatMessage: (descriptor: { id: string }) => descriptor.id },
    locale: "en-US",
  }),
}));

vi.mock("@/components/ai-elements/code-block.js", () => ({
  CodeBlock: (props: { code: string; contentClassName?: string; language?: string }) => (
    <pre data-content-class={props.contentClassName} data-language={props.language}>
      {props.code}
    </pre>
  ),
}));

import { ThemePreviewCard } from "@/settings/SettingsPageParts.js";
import { SETTINGS_PREVIEW_CODE } from "@/lib/codePreviewPreferences.js";

/** React SSR 对文本节点的转义规则，与 renderToStaticMarkup 的输出保持一致。 */
function escapeHtmlText(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#x27;");
}

describe("ThemePreviewCard", () => {
  it("renders the whole Python preview inside a min-height area without nested scrolling", () => {
    // 预览容器只保底 176px（min-h-44），不再固定高度 + 内部滚动；
    // 这里同时确认完整示例代码（含箭头、引号等会被转义的字符）都传给预览，
    // 避免像 QA-001 那样只渲染出末尾一行。
    const html = renderToStaticMarkup(
      <ThemePreviewCard
        mode="light"
        title="Light"
        themeName="GitHub Light"
        theme="github-light"
        isActive
        showLineNumbers
        wrapLongLines={false}
        fontSizePx={14}
      />,
    );

    expect(html).toContain('data-content-class="min-h-44"');
    expect(html).toContain('data-language="python"');
    expect(html).not.toContain('data-language="typescript"');
    for (const line of SETTINGS_PREVIEW_CODE.split("\n").filter((line) => line.trim())) {
      expect(html).toContain(escapeHtmlText(line));
    }
  });

  it("uses a Python Hello World sample with syntax-relevant escaping", () => {
    expect(SETTINGS_PREVIEW_CODE).toContain('def greet(name: str) -> str:');
    expect(SETTINGS_PREVIEW_CODE).toContain('return f"Hello, {name}!"');
    expect(SETTINGS_PREVIEW_CODE).toContain('if __name__ == "__main__":');
    expect(SETTINGS_PREVIEW_CODE).toContain('print(greet("WitCode"))');
    // 旧 TypeScript 示例的结尾不能再出现在预览里（QA-001 只剩 `};`）。
    expect(SETTINGS_PREVIEW_CODE).not.toContain("};");
  });
});