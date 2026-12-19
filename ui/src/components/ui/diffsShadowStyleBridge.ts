/**
 * @pierre/diffs 在 Shadow DOM 内通过 innerHTML 写入行布局（[data-content] / [data-gutter] 的
 * `style="grid-row: span N"`）和主题 `<style data-theme-css>` / 注入 `<style data-unsafe-css>`。
 *
 * 桌面端 Tauri 会在构建时给 index.html 里的 `<style>` 补上 style nonce，运行时 WebView2 的
 * CSP 同时带有 `'unsafe-inline'` 和 random nonce；按 CSP3 规则，只要出现 nonce/hash，
 * `'unsafe-inline'` 就整体失效。结果是：
 * - innerHTML 解析出来的 style 属性被拦截，`grid-row: span N` 不生效，所有代码行全部挤进
 *   第一条 grid 轨道叠在一起，只剩最后一行可见（设置页代码预览只剩 `};`，消息代码块只剩 `</html>`）；
 * - 没有 nonce 的动态 `<style>` 也被拦截，主题 token 颜色和注释高亮 CSS 一起失效。
 *
 * React 通过 CSSOM（`element.style.setProperty`）写的样式不受该拦截影响。这里在 Shadow DOM 上
 * 挂一个轻量桥接：把被拦截的行内声明用 CSSOM 重新落一遍，把被拦截的 `<style>` 文本转成
 * 可构造样式表（`adoptedStyleSheets` 同样不受 CSP 拦截）补挂到同一个 Shadow Root。
 * 正常无 CSP 拦截或以后修复了 CSP 时，这些元素本身已生效，桥接不会做任何改动。
 */

export interface ParsedInlineStyleDeclaration {
  property: string;
  value: string;
  important: boolean;
}

function splitTopLevelDeclarations(styleText: string): string[] {
  const segments: string[] = [];
  let current = "";
  let quote: string | null = null;
  let parenDepth = 0;

  const pushCurrent = () => {
    if (current.trim()) {
      segments.push(current);
    }
    current = "";
  };

  for (let index = 0; index < styleText.length; index += 1) {
    const char = styleText[index]!;
    if (quote) {
      current += char;
      if (char === "\\") {
        const nextChar = styleText[index + 1];
        if (nextChar !== undefined) {
          current += nextChar;
          index += 1;
        }
        continue;
      }
      if (char === quote) {
        quote = null;
      }
      continue;
    }

    if (char === '"' || char === "'") {
      quote = char;
      current += char;
      continue;
    }
    if (char === "(") {
      parenDepth += 1;
      current += char;
      continue;
    }
    if (char === ")") {
      parenDepth = Math.max(0, parenDepth - 1);
      current += char;
      continue;
    }
    if (char === ";" && parenDepth === 0) {
      pushCurrent();
      continue;
    }
    current += char;
  }
  pushCurrent();
  return segments;
}

/**
 * 解析内联 style 文本为声明列表。CSSOM 被 CSP 拦截时 `element.style` 是空的，但
 * `element.getAttribute("style")` 仍保留原始字符串；由这里拆出属性后改用 CSSOM 重新写入。
 * 只按顶层分号切分（跳过引号与括号内部），支持自定义属性和 `!important`。
 */
export function parseInlineStyleDeclarations(
  styleText: string | null | undefined,
): ParsedInlineStyleDeclaration[] {
  if (!styleText) {
    return [];
  }

  const declarations: ParsedInlineStyleDeclaration[] = [];
  for (const segment of splitTopLevelDeclarations(styleText)) {
    const colonIndex = segment.indexOf(":");
    if (colonIndex <= 0) {
      continue;
    }
    const property = segment.slice(0, colonIndex).trim();
    if (!property) {
      continue;
    }
    let value = segment.slice(colonIndex + 1).trim();
    if (!value) {
      continue;
    }
    let important = false;
    const importantMatch = /\s*!\s*important\s*$/i.exec(value);
    if (importantMatch) {
      important = true;
      value = value.slice(0, importantMatch.index).trim();
      if (!value) {
        continue;
      }
    }
    declarations.push({ property, value, important });
  }
  return declarations;
}

/**
 * 返回某个元素在“内联样式被 CSP 拦截”时需要补写的声明。
 * 若 CSSOM 已经持有任意声明（无 CSP 拦截，或 React / 本桥接已写入），返回空数组，避免覆盖库后续的 CSSOM 更新。
 */
export function resolveBlockedInlineStyleDeclarations(
  styleText: string | null | undefined,
  appliedDeclarationCount: number,
): ParsedInlineStyleDeclaration[] {
  if (appliedDeclarationCount > 0) {
    return [];
  }
  return parseInlineStyleDeclarations(styleText);
}

/**
 * 扫描 root（Shadow Root 或任意子树）内被 CSP 拦截的内联 style 属性，并用 CSSOM 重新写入。
 * 返回实际补写的元素数，便于测试与诊断。
 */
export function repairBlockedInlineStyleAttributes(root: ParentNode): number {
  if (typeof (root as { querySelectorAll?: unknown }).querySelectorAll !== "function") {
    return 0;
  }
  let repairedCount = 0;
  for (const element of root.querySelectorAll<HTMLElement>("[style]")) {
    if (!element.style || typeof element.style.setProperty !== "function") {
      continue;
    }
    const declarations = resolveBlockedInlineStyleDeclarations(
      element.getAttribute("style"),
      element.style.length,
    );
    if (declarations.length === 0) {
      continue;
    }
    let applied = false;
    for (const { property, value, important } of declarations) {
      try {
        element.style.setProperty(property, value, important ? "important" : "");
        applied = true;
      } catch {
        // 单个非法声明跳过，不能阻断整段行布局的补写。
      }
    }
    if (applied && element.style.length > 0) {
      repairedCount += 1;
    }
  }
  return repairedCount;
}

export interface ShadowStyleSnapshot {
  cssText: string;
  /** 原生 <style> 是否已成功生效（`style.sheet != null`）。 */
  nativelyApplied: boolean;
}

export interface ShadowStyleMirrorEntry {
  key: string;
  cssText: string;
}

export interface ShadowStyleMirrorPlan {
  /** 当前影子根里需要由 adoptedStyleSheets 补挂的样式，按 DOM 顺序排列。 */
  entries: ShadowStyleMirrorEntry[];
  /** 被移出 DOM 或已原生生效的 key，需要从既有镜像里清理。 */
  removedKeys: string[];
}

/**
 * 纯函数：给定影子根内 `<style>` 的快照与既有镜像 key，决定每个样式元素应不应该镜像。
 * 只有原生 `<style>` 被拦截（sheet 为 null）且文本非空时才镜像；原生生效时不再重复挂载。
 */
export function planShadowStyleMirrors(
  snapshots: ReadonlyMap<string, ShadowStyleSnapshot>,
  existingMirrorKeys: ReadonlySet<string>,
): ShadowStyleMirrorPlan {
  const entries: ShadowStyleMirrorEntry[] = [];
  const activeKeys = new Set<string>();
  for (const [key, snapshot] of snapshots) {
    if (snapshot.nativelyApplied) {
      continue;
    }
    if (!snapshot.cssText.trim()) {
      continue;
    }
    entries.push({ key, cssText: snapshot.cssText });
    activeKeys.add(key);
  }

  const removedKeys = [...existingMirrorKeys].filter((key) => !activeKeys.has(key));
  return { entries, removedKeys };
}

function areStyleSheetListsEqual(
  current: readonly CSSStyleSheet[],
  next: readonly CSSStyleSheet[],
): boolean {
  if (current.length !== next.length) {
    return false;
  }
  for (let index = 0; index < current.length; index += 1) {
    if (current[index] !== next[index]) {
      return false;
    }
  }
  return true;
}

function supportsConstructableStyleSheets(shadowRoot: ShadowRoot): boolean {
  return (
    typeof CSSStyleSheet === "function" &&
    typeof CSSStyleSheet.prototype.replaceSync === "function" &&
    Array.isArray(shadowRoot.adoptedStyleSheets)
  );
}

/**
 * 为一个 @pierre/diffs 的 Shadow Root 安装 CSP 样式桥接。
 * 返回清理函数：断开 MutationObserver，并撤下本桥接挂载的样式表。
 */
export function attachDiffsShadowStyleBridge(shadowRoot: ShadowRoot): () => void {
  interface MirroredEntry {
    element: HTMLStyleElement;
    sheet: CSSStyleSheet;
    cssText: string;
  }

  let disposed = false;
  let scheduled = false;
  const mirrored = new Map<string, MirroredEntry>();
  // 已经挂到 adoptedStyleSheets 的本桥接样式表集合，用于在重排时保留不属于本桥接的表。
  let ownedSheets = new Set<CSSStyleSheet>();

  const reconcileMirrors = () => {
    if (!supportsConstructableStyleSheets(shadowRoot)) {
      return;
    }

    const styleElements = Array.from(shadowRoot.querySelectorAll("style"));
    const snapshots = new Map<string, ShadowStyleSnapshot>();
    const elementByKey = new Map<string, HTMLStyleElement>();
    styleElements.forEach((element, index) => {
      // 用 DOM 顺序索引作为 key：@pierre/diffs 每次重渲染都可能重建 <style> 节点，
      // 按位置复用样式表即可保持 adoptedStyleSheets 的层叠顺序稳定。
      const key = `style:${index}`;
      snapshots.set(key, {
        cssText: element.textContent ?? "",
        nativelyApplied: element.sheet != null,
      });
      elementByKey.set(key, element);
    });

    const plan = planShadowStyleMirrors(snapshots, new Set(mirrored.keys()));
    for (const key of plan.removedKeys) {
      mirrored.delete(key);
    }

    const orderedEntries: MirroredEntry[] = [];
    for (const { key, cssText } of plan.entries) {
      const element = elementByKey.get(key);
      if (!element) {
        continue;
      }
      const existing = mirrored.get(key);
      if (existing && existing.element === element) {
        if (existing.cssText !== cssText) {
          try {
            existing.sheet.replaceSync(cssText);
            existing.cssText = cssText;
          } catch {
            mirrored.delete(key);
            continue;
          }
        }
        orderedEntries.push(existing);
        continue;
      }
      if (existing) {
        mirrored.delete(key);
      }
      try {
        const sheet = new CSSStyleSheet();
        sheet.replaceSync(cssText);
        const entry: MirroredEntry = { element, sheet, cssText };
        mirrored.set(key, entry);
        orderedEntries.push(entry);
      } catch {
        // 构造样式表不可用或样式文本无法同步解析时跳过，不影响行布局修复。
      }
    }

    const nextOwned = new Set<CSSStyleSheet>();
    const mirrorSheets: CSSStyleSheet[] = [];
    for (const entry of orderedEntries) {
      nextOwned.add(entry.sheet);
      mirrorSheets.push(entry.sheet);
    }

    const currentSheets = Array.from(shadowRoot.adoptedStyleSheets);
    const foreignSheets = currentSheets.filter((sheet) => !ownedSheets.has(sheet));
    const nextSheets = [...foreignSheets, ...mirrorSheets];
    if (!areStyleSheetListsEqual(currentSheets, nextSheets)) {
      try {
        shadowRoot.adoptedStyleSheets = nextSheets;
      } catch {
        // adoptedStyleSheets 不可写（旧环境）时放弃镜像，保持其余修复。
      }
    }
    ownedSheets = nextOwned;
  };

  const sync = () => {
    if (disposed) {
      return;
    }
    repairBlockedInlineStyleAttributes(shadowRoot);
    reconcileMirrors();
  };

  const scheduleSync = () => {
    if (disposed || scheduled) {
      return;
    }
    scheduled = true;
    queueMicrotask(() => {
      scheduled = false;
      sync();
    });
  };

  sync();

  const observer =
    typeof MutationObserver === "function"
      ? new MutationObserver(() => {
          scheduleSync();
        })
      : null;
  observer?.observe(shadowRoot, {
    childList: true,
    subtree: true,
    characterData: true,
    attributes: true,
    attributeFilter: ["style"],
  });

  return () => {
    if (disposed) {
      return;
    }
    disposed = true;
    observer?.disconnect();
    if (
      supportsConstructableStyleSheets(shadowRoot) &&
      ownedSheets.size > 0
    ) {
      try {
        shadowRoot.adoptedStyleSheets = Array.from(shadowRoot.adoptedStyleSheets).filter(
          (sheet) => !ownedSheets.has(sheet),
        );
      } catch {
        // 清理失败不影响组件卸载。
      }
    }
    ownedSheets = new Set<CSSStyleSheet>();
    mirrored.clear();
  };
}
