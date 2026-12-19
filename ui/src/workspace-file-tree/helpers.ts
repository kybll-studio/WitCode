import { sortInstalledEditorsForOpenWith } from "@/lib/openWithEditors.js";
import { toFileUrl } from "@/lib/path.js";
import type { WorkspaceFileTreeRow } from "@/workspace-file-tree/model.js";

export function toError(value: unknown): Error {
  return value instanceof Error ? value : new Error(String(value));
}

export function replaceSetValue(set: Set<string>, value: string, present: boolean): Set<string> {
  const next = new Set(set);
  if (present) {
    next.add(value);
  } else {
    next.delete(value);
  }
  return next;
}

function isMacLike(): boolean {
  if (typeof navigator === "undefined") {
    return false;
  }

  return /mac/i.test(navigator.userAgent);
}

function isWindowsLike(): boolean {
  if (typeof navigator === "undefined") {
    return false;
  }

  return /windows/i.test(navigator.userAgent);
}

/**
 * 本机系统文件管理器在 main 侧对应的编辑器 id：finder / explorer 收到文件路径时
 * 走 shell.showItemInFolder（打开所在目录并选中该文件）。其他平台没有统一定位能力，返回 null。
 */
export function getSystemFileLocatorEditorId(): "finder" | "explorer" | null {
  if (isMacLike()) {
    return "finder";
  }
  if (isWindowsLike()) {
    return "explorer";
  }
  return null;
}

/** 当前桌面壳是否运行在 Windows（WebView2）上。 */
export function isWindowsLikePlatform(): boolean {
  return isWindowsLike();
}

/**
 * Windows 本地定位目标需要盘符绝对路径（`C:\...`/`C:/...`）或 UNC（`\\server\...`）。
 * 单个前导 `/` 或 `\`（例如空工作区把裸文件名拼成的 `/pelican-bike.html`）在 Windows 上
 * 是相对当前盘符根路径，直接交给 Explorer 只会打开一个无关的盘符根窗口。
 */
export function isAmbiguousWindowsRootRelativePath(path: string): boolean {
  const trimmed = path.trim();
  return /^[\\/](?![\\/])/.test(trimmed) && !/^[a-zA-Z]:/.test(trimmed);
}

export function getFileManagerLabel(intl: { formatMessage: (desc: { id: string }) => string }) {
  if (isMacLike()) {
    return intl.formatMessage({ id: "appHeader.openInFinder" });
  }

  if (isWindowsLike()) {
    return intl.formatMessage({ id: "appHeader.openInFileExplorer" });
  }

  return intl.formatMessage({ id: "appHeader.openInFileManager" });
}

export function isWorkspaceFileTreeHtmlFile(
  row: Pick<WorkspaceFileTreeRow, "path" | "type">,
): boolean {
  if (row.type !== "file") {
    return false;
  }

  return /\.(?:html|htm)$/i.test(row.path);
}

/**
 * 文件树 HTML 点击的导航输入：源 `file://` URL 交给内嵌浏览器平台桥，由 main 校验工作区
 * 边界并签发 `witcode-html://` 预览地址（FR-2）；直接 `file://` 不会进入 guest。
 */
export function createWorkspaceFileTreeHtmlBrowserUrl(
  row: Pick<WorkspaceFileTreeRow, "path" | "type">,
): string | null {
  if (!isWorkspaceFileTreeHtmlFile(row)) {
    return null;
  }

  return toFileUrl(row.path);
}

export const sortInstalledEditorsForFileTree = sortInstalledEditorsForOpenWith;
