import { describe, expect, it } from "vitest";
import {
  isPatchPreviewWithoutChanges,
  shouldFallbackPatchPreviewToFile,
} from "./patchDiffPreview.js";

// 用户实测 B3：变更记录只保存了文件末尾一行上下文时，PatchDiff 如实只渲染这一行，
// 侧边栏看起来几乎空白。这类没有可见增删的 patch 必须回退到整文件预览。
const tailContextOnlyPatch = [
  "--- a/pelican-bike.html",
  "+++ b/pelican-bike.html",
  "@@ -502,1 +502,1 @@",
  " </html>",
].join("\n");

const normalEditPatch = [
  "--- a/pelican-bike.html",
  "+++ b/pelican-bike.html",
  "@@ -12,3 +12,3 @@",
  "     overflow: hidden;",
  "-    font-family: Arial, sans-serif;",
  "+    font-family: Arial, Helvetica, sans-serif;",
  "   }",
].join("\n");

const createdFilePatch = [
  "--- /dev/null",
  "+++ b/pelican-bike.html",
  "@@ -0,0 +1,2 @@",
  "+<!DOCTYPE html>",
  "+</html>",
].join("\n");

const metadataOnlyPatch = [
  "diff --git a/pelican-bike.html b/pelican-bike.html",
  "similarity index 100%",
  "rename from pelican-bike-old.html",
  "rename to pelican-bike.html",
].join("\n");

const multiFilePatch = [
  "diff --git a/a.html b/a.html",
  "--- a/a.html",
  "+++ b/a.html",
  "@@ -1,1 +1,1 @@",
  "-old",
  "+new",
  "diff --git a/b.html b/b.html",
  "--- a/b.html",
  "+++ b/b.html",
  "@@ -1,1 +1,1 @@",
  " </html>",
].join("\n");

describe("isPatchPreviewWithoutChanges", () => {
  it("flags a hunk made only of context lines", () => {
    expect(isPatchPreviewWithoutChanges(tailContextOnlyPatch)).toBe(true);
  });

  it("does not flag a hunk with additions or deletions", () => {
    expect(isPatchPreviewWithoutChanges(normalEditPatch)).toBe(false);
  });

  it("does not flag metadata-only patches without a hunk", () => {
    expect(isPatchPreviewWithoutChanges(metadataOnlyPatch)).toBe(false);
  });

  it("ignores the no-newline marker and trailing newlines", () => {
    const patch = `${tailContextOnlyPatch}\n\\ No newline at end of file\n`;
    expect(isPatchPreviewWithoutChanges(patch)).toBe(true);
  });
});

describe("shouldFallbackPatchPreviewToFile", () => {
  it("falls back to the full file preview for a context-only single-file patch", () => {
    expect(shouldFallbackPatchPreviewToFile(tailContextOnlyPatch)).toBe(true);
  });

  it("keeps the diff for real edits", () => {
    expect(shouldFallbackPatchPreviewToFile(normalEditPatch)).toBe(false);
  });

  it("keeps the existing lightweight preview for created/deleted files", () => {
    expect(shouldFallbackPatchPreviewToFile(createdFilePatch)).toBe(false);
  });

  it("keeps the existing preview for metadata-only and multi-file patches", () => {
    expect(shouldFallbackPatchPreviewToFile(metadataOnlyPatch)).toBe(false);
    expect(shouldFallbackPatchPreviewToFile(multiFilePatch)).toBe(false);
  });

  it("does not fall back for empty input", () => {
    expect(shouldFallbackPatchPreviewToFile("")).toBe(false);
  });
});