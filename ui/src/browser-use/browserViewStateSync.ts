import {
  DEFAULT_BROWSER_URL,
  displayBrowserUrl,
  type BrowserState,
} from "@/embeddedBrowserHelpers.js";
import type { BrowserUseViewState } from "@/lib/workspaceSidePane.js";

export interface RemoteBrowserViewStateUpdate {
  browserState: BrowserState;
  /**
   * 需要写回地址栏的值；`null` 表示 URL 未变化（不要覆盖用户正在编辑的草稿）。
   * 切换到 `about:blank` 时值为空字符串。
   */
  addressValue: string | null;
  hasNavigated: boolean;
}

/** 归一化 main 权威状态里的 URL；空串/纯空白视为缺失。 */
export function normalizeRemoteViewStateUrl(
  state: BrowserUseViewState | null | undefined,
): string | undefined {
  const trimmed = state?.url?.trim();
  return trimmed ? trimmed : undefined;
}

/**
 * 把 main `onBrowserViewState` 的权威状态合入 renderer BrowserState。
 *
 * - url 存在时同步 `currentUrl` 并解除空态（真实页面）；`about:blank` 保持空态语义；
 *   url 缺失时保留既有 `currentUrl`，恢复出来的空态不会被错误隐藏。
 * - loading / title / canGoBack / canGoForward 始终以 main 为权威。
 * - 仅在 url 相对当前 `currentUrl` 变化时改写地址栏，避免标题/loading/元数据刷新覆盖输入草稿。
 */
export function applyRemoteBrowserViewState(
  prev: BrowserState,
  state: BrowserUseViewState,
  options: { hasNavigated: boolean },
): RemoteBrowserViewStateUpdate {
  const url = normalizeRemoteViewStateUrl(state);
  const hasTitle = typeof state.title === "string" && state.title.length > 0;
  const urlChanged = url !== undefined && url !== prev.currentUrl;
  const browserState: BrowserState = {
    ...prev,
    canGoBack: state.canGoBack === true,
    canGoForward: state.canGoForward === true,
    currentUrl: url ?? prev.currentUrl,
    isLoading: state.loading === true,
    isReady: true,
    title: hasTitle ? state.title! : "",
  };
  return {
    browserState,
    addressValue: urlChanged ? displayBrowserUrl(url) : null,
    hasNavigated: options.hasNavigated || (url !== undefined && url !== DEFAULT_BROWSER_URL),
  };
}

/** 幂等比较，用于避免权威状态 effect 在无变化时反复触发渲染。 */
export function browserStatesEqual(a: BrowserState, b: BrowserState): boolean {
  return (
    a.canGoBack === b.canGoBack &&
    a.canGoForward === b.canGoForward &&
    a.currentUrl === b.currentUrl &&
    a.errorMessage === b.errorMessage &&
    a.loadErrorCode === b.loadErrorCode &&
    a.guestFailure === b.guestFailure &&
    a.isLoading === b.isLoading &&
    a.isReady === b.isReady &&
    a.title === b.title
  );
}
