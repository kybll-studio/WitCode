import { describe, expect, it } from "vitest";
import {
  createWorkspaceFileTreeHtmlBrowserUrl,
  isAmbiguousWindowsRootRelativePath,
  isWorkspaceFileTreeHtmlFile,
} from "@/workspace-file-tree/helpers.js";

describe("Windows reveal path validation", () => {
  it("rejects single-slash root-relative paths that Explorer resolves against the current drive", () => {
    // 空工作区拼出的 `/pelican-bike.html`：Windows 上会把当前盘符根当成目标，打开无关窗口。
    expect(isAmbiguousWindowsRootRelativePath("/pelican-bike.html")).toBe(true);
    expect(isAmbiguousWindowsRootRelativePath("\\pelican-bike.html")).toBe(true);
    expect(isAmbiguousWindowsRootRelativePath("  /nested/file.html  ")).toBe(true);

    // 盘符路径（正反斜杠）、UNC、相对路径与 POSIX 路径不在此列。
    expect(isAmbiguousWindowsRootRelativePath("C:\\work\\pelican-bike.html")).toBe(false);
    expect(isAmbiguousWindowsRootRelativePath("C:/work/pelican-bike.html")).toBe(false);
    expect(isAmbiguousWindowsRootRelativePath("c:/work/中文 目录/pelican bike.html")).toBe(false);
    expect(isAmbiguousWindowsRootRelativePath("\\\\server\\share\\index.html")).toBe(false);
    expect(isAmbiguousWindowsRootRelativePath("\\\\wsl.localhost\\Ubuntu\\home\\me\\index.html")).toBe(
      false,
    );
    expect(isAmbiguousWindowsRootRelativePath("relative/file.html")).toBe(false);
    expect(isAmbiguousWindowsRootRelativePath("pelican-bike.html")).toBe(false);
    expect(isAmbiguousWindowsRootRelativePath("")).toBe(false);
  });
});

describe("workspace file tree HTML browser input", () => {
  it("only produces a source file URL for .html/.htm files", () => {
    const url = createWorkspaceFileTreeHtmlBrowserUrl({
      path: "C:\\work\\demo\\index.html",
      type: "file",
    } as never);
    expect(url).toBeTruthy();
    expect(url?.startsWith("file://")).toBe(true);
    expect(url).toContain("index.html");
    // 签名密钥只在 main：renderer 不伪造 witcode-html:// 地址。
    expect(url?.startsWith("witcode-html:")).toBe(false);

    expect(
      createWorkspaceFileTreeHtmlBrowserUrl({ path: "C:\\work\\readme.md", type: "file" } as never),
    ).toBeNull();
    expect(
      createWorkspaceFileTreeHtmlBrowserUrl({ path: "C:\\work\\folder.html", type: "directory" } as never),
    ).toBeNull();
    expect(isWorkspaceFileTreeHtmlFile({ path: "page.HTM", type: "file" } as never)).toBe(true);
  });
});
