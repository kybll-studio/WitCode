import { BROWSER_LOCAL_PREVIEW_SCHEME } from "@witcode/shared";

/**
 * 本地 HTML 预览的分类辅助（FR-2）。
 *
 * 渲染进程不持有签名密钥，也不能自己拼 `witcode-html://` 签名 URL；文件树只把源 `file://`
 * 交给内嵌浏览器桥，由 main 校验工作区边界后签发票据并加载。没有内嵌浏览器的壳层绝不能
 * 直接 `window.open` 本地文件或预览协议，避免绕过 main 的准入与验签。
 */
export function isLocalHtmlFileUrl(url: string): boolean {
  try {
    const parsed = new URL(url);
    return (
      parsed.protocol === "file:" &&
      !parsed.host &&
      !parsed.username &&
      !parsed.password &&
      // 拒绝 `file:////server/share/index.html` 这类空 host 但 pathname 以 // 开头的 UNC 变体。
      !parsed.pathname.startsWith("//") &&
      /\.html?$/i.test(parsed.pathname)
    );
  } catch {
    return false;
  }
}

/** `file:` 或 `witcode-html:` 只能由桌面内嵌浏览器经平台桥处理。 */
export function isLocalOnlyBrowserUrl(url: string): boolean {
  try {
    const protocol = new URL(url).protocol;
    return protocol === "file:" || protocol === `${BROWSER_LOCAL_PREVIEW_SCHEME}:`;
  } catch {
    return false;
  }
}
