import { afterEach, describe, expect, it, vi } from "vitest";
import {
  attachDiffsShadowStyleBridge,
  parseInlineStyleDeclarations,
  planShadowStyleMirrors,
  repairBlockedInlineStyleAttributes,
  resolveBlockedInlineStyleDeclarations,
} from "@/components/ui/diffsShadowStyleBridge.js";

describe("parseInlineStyleDeclarations", () => {
  it("parses @pierre/diffs row-span and buffer styles", () => {
    expect(parseInlineStyleDeclarations("grid-row: span 40")).toEqual([
      { property: "grid-row", value: "span 40", important: false },
    ]);
    expect(
      parseInlineStyleDeclarations("grid-row: span 4;min-height:calc(4 * 1lh);"),
    ).toEqual([
      { property: "grid-row", value: "span 4", important: false },
      { property: "min-height", value: "calc(4 * 1lh)", important: false },
    ]);
  });

  it("handles custom properties, !important, quotes and parentheses with semicolons", () => {
    expect(
      parseInlineStyleDeclarations(
        `--diffs-token: "a;b"; color: rgb(1, 2, 3) !important; content: 'x;y';`,
      ),
    ).toEqual([
      { property: "--diffs-token", value: '"a;b"', important: false },
      { property: "color", value: "rgb(1, 2, 3)", important: true },
      { property: "content", value: "'x;y'", important: false },
    ]);
  });

  it("ignores empty and malformed declarations", () => {
    expect(parseInlineStyleDeclarations(null)).toEqual([]);
    expect(parseInlineStyleDeclarations("")).toEqual([]);
    expect(parseInlineStyleDeclarations(" ; grid-row; : span 2; color: ;")).toEqual([]);
  });
});

describe("resolveBlockedInlineStyleDeclarations", () => {
  it("re-applies declarations only when CSSOM holds none (CSP blocked the style attribute)", () => {
    expect(resolveBlockedInlineStyleDeclarations("grid-row: span 5", 0)).toEqual([
      { property: "grid-row", value: "span 5", important: false },
    ]);
    // 无 CSP 拦截时浏览器已把声明写入 style，不能再覆盖库后续的 CSSOM 更新。
    expect(resolveBlockedInlineStyleDeclarations("grid-row: span 5", 1)).toEqual([]);
  });
});

function createFakeBlockedElement(rawStyle: string, appliedCount = 0) {
  const applied: Array<{ property: string; value: string; priority: string }> = [];
  let count = appliedCount;
  const element = {
    applied,
    getAttribute: (name: string) => (name === "style" ? rawStyle : null),
    style: {
      get length() {
        return count;
      },
      setProperty(property: string, value: string, priority = "") {
        applied.push({ property, value, priority });
        count += 1;
      },
    },
  };
  return element;
}

describe("repairBlockedInlineStyleAttributes", () => {
  it("re-applies blocked grid-row spans on content and gutter through CSSOM", () => {
    const content = createFakeBlockedElement("grid-row: span 40");
    const gutter = createFakeBlockedElement("grid-row: span 40");
    const alreadyApplied = createFakeBlockedElement("grid-row: span 40", 1);
    const root = {
      querySelectorAll: (selector: string) => {
        expect(selector).toBe("[style]");
        return [content, gutter, alreadyApplied];
      },
    } as unknown as ParentNode;

    const repaired = repairBlockedInlineStyleAttributes(root);

    expect(repaired).toBe(2);
    expect(content.applied).toEqual([
      { property: "grid-row", value: "span 40", priority: "" },
    ]);
    expect(gutter.applied).toEqual([
      { property: "grid-row", value: "span 40", priority: "" },
    ]);
    expect(alreadyApplied.applied).toEqual([]);
  });
});

describe("planShadowStyleMirrors", () => {
  it("mirrors only styles blocked by CSP and drops stale or emptied entries", () => {
    const snapshots = new Map([
      ["style:0", { cssText: ":host{color:red}", nativelyApplied: false }],
      ["style:1", { cssText: ":host{color:blue}", nativelyApplied: true }],
      ["style:2", { cssText: "   ", nativelyApplied: false }],
      ["style:3", { cssText: "[data-utility-button]{display:flex}", nativelyApplied: false }],
    ]);

    const plan = planShadowStyleMirrors(snapshots, new Set(["style:0", "style:1", "style:2", "stale"]));

    expect(plan.entries).toEqual([
      { key: "style:0", cssText: ":host{color:red}" },
      { key: "style:3", cssText: "[data-utility-button]{display:flex}" },
    ]);
    expect(plan.removedKeys).toEqual(["style:1", "style:2", "stale"]);
  });
});

class FakeCSSStyleSheet {
  cssText = "";
  replaceSync(cssText: string) {
    this.cssText = cssText;
  }
}

describe("attachDiffsShadowStyleBridge", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("mirrors CSP-blocked theme/unsafe styles into adoptedStyleSheets while keeping the base sheet", () => {
    const baseSheet = new FakeCSSStyleSheet();
    baseSheet.cssText = "base";
    const themeStyle = {
      textContent: "@layer base, theme, rendered, unsafe;@layer rendered{:host{--diffs-fg:#fff}}",
      sheet: null,
    };
    const unsafeStyle = {
      textContent: "@layer unsafe{[data-utility-button]{display:flex}}",
      sheet: null,
    };
    const content = createFakeBlockedElement("grid-row: span 5");
    const shadowRoot = {
      adoptedStyleSheets: [baseSheet as unknown as CSSStyleSheet],
      querySelectorAll: (selector: string) => {
        if (selector === "style") return [themeStyle, unsafeStyle];
        if (selector === "[style]") return [content];
        return [];
      },
    } as unknown as ShadowRoot;

    vi.stubGlobal("CSSStyleSheet", FakeCSSStyleSheet);

    const cleanup = attachDiffsShadowStyleBridge(shadowRoot);

    const sheets = shadowRoot.adoptedStyleSheets;
    expect(sheets).toHaveLength(3);
    expect(sheets[0]).toBe(baseSheet);
    expect((sheets[1] as unknown as FakeCSSStyleSheet).cssText).toContain("--diffs-fg");
    expect((sheets[2] as unknown as FakeCSSStyleSheet).cssText).toContain(
      "[data-utility-button]",
    );
    expect(content.applied).toEqual([
      { property: "grid-row", value: "span 5", priority: "" },
    ]);

    cleanup();
    expect(shadowRoot.adoptedStyleSheets).toEqual([baseSheet]);
  });

  it("re-syncs blocked layout and theme CSS when the shadow DOM mutates", async () => {
    const observerCallbacks: Array<() => void> = [];
    class FakeMutationObserver {
      constructor(callback: () => void) {
        observerCallbacks.push(callback);
      }
      observe() {}
      disconnect() {}
    }
    vi.stubGlobal("MutationObserver", FakeMutationObserver);
    vi.stubGlobal("CSSStyleSheet", FakeCSSStyleSheet);

    const baseSheet = new FakeCSSStyleSheet();
    const themeStyle = {
      textContent: ":host{--diffs-fg:#fff}",
      sheet: null,
    };
    let content = createFakeBlockedElement("grid-row: span 5");
    const shadowRoot = {
      adoptedStyleSheets: [baseSheet as unknown as CSSStyleSheet],
      querySelectorAll: (selector: string) => {
        if (selector === "style") return [themeStyle];
        if (selector === "[style]") return [content];
        return [];
      },
    } as unknown as ShadowRoot;

    const cleanup = attachDiffsShadowStyleBridge(shadowRoot);
    expect(shadowRoot.adoptedStyleSheets).toHaveLength(2);
    const mirroredSheet = shadowRoot.adoptedStyleSheets[1] as unknown as FakeCSSStyleSheet;
    expect(mirroredSheet.cssText).toBe(":host{--diffs-fg:#fff}");

    // 模拟流式/高亮重写：行数变化 + 新 DOM 节点 + 主题 CSS 更新。
    content = createFakeBlockedElement("grid-row: span 9");
    themeStyle.textContent = ":host{--diffs-fg:#000}";
    observerCallbacks[0]?.();
    await new Promise<void>((resolve) => queueMicrotask(resolve));

    expect(content.applied).toEqual([
      { property: "grid-row", value: "span 9", priority: "" },
    ]);
    // 同一 key 复用同一张构造样式表，保持 adoptedStyleSheets 顺序稳定。
    expect(shadowRoot.adoptedStyleSheets[1]).toBe(mirroredSheet);
    expect(mirroredSheet.cssText).toBe(":host{--diffs-fg:#000}");

    cleanup();
  });

  it("leaves natively applied style elements alone", () => {
    vi.stubGlobal("CSSStyleSheet", FakeCSSStyleSheet);
    const baseSheet = new FakeCSSStyleSheet();
    const nativeStyle = { textContent: ":host{color:red}", sheet: {} };
    const shadowRoot = {
      adoptedStyleSheets: [baseSheet as unknown as CSSStyleSheet],
      querySelectorAll: (selector: string) => (selector === "style" ? [nativeStyle] : []),
    } as unknown as ShadowRoot;

    const cleanup = attachDiffsShadowStyleBridge(shadowRoot);

    expect(shadowRoot.adoptedStyleSheets).toEqual([baseSheet]);
    cleanup();
    expect(shadowRoot.adoptedStyleSheets).toEqual([baseSheet]);
  });
});
