import {
  BROWSER_LOCAL_PREVIEW_SCHEME,
  DEFAULT_LOCALE,
  isLocale,
  type IPlatformService,
  type Locale,
} from "@witcode/shared";
import { LOCALE_MESSAGES } from "@/i18n/localeMessages.js";

/**
 * 本地 HTML 预览的签名桥（FR-2）。
 *
 * 渲染进程不持有签名密钥，也不能自行拼接 `witcode-html://` 地址：这里只通过
 * `platform.signBrowserPreviewUrl` 请 main 校验工作区边界、文件类型与路径后签发短时票据；
 * 失败时返回固定错误码并由调用方给出可读提示，绝不把原始 `file://` 交给内嵌浏览器。
 */

/** 任意 `file:` URL（用于拦截并统一走签名预览，而不是透传给内嵌浏览器）。 */
export function isLocalFileUrl(url: string): boolean {
  const trimmed = url.trim();
  if (!trimmed) return false;
  try {
    return new URL(trimmed).protocol === "file:";
  } catch {
    return /^file:/i.test(trimmed);
  }
}

/** 仅接受 main 签发的 `witcode-html://<host>/<encoded-root>/<encoded-rel>` 形式。 */
export function isSignedLocalPreviewUrl(url: string): boolean {
  try {
    const parsed = new URL(url);
    return (
      parsed.protocol === `${BROWSER_LOCAL_PREVIEW_SCHEME}:` &&
      parsed.host.length > 0 &&
      parsed.pathname.length > 1
    );
  } catch {
    return false;
  }
}

/** Rust `PreviewSignError::code()` 与前端本地失败码 → i18n 文案 key。 */
export function localHtmlPreviewFailureMessageId(code: string): string {
  switch (code) {
    case "outside_workspace":
      return "chat.previewCards.localHtmlPreview.outsideWorkspace";
    case "workspace_root_unsafe":
    case "workspace_root_not_found":
    case "invalid_workspace_root":
    case "workspace_unavailable":
      return "chat.previewCards.localHtmlPreview.workspaceUnsupported";
    case "target_not_found":
    case "invalid_target":
    case "invalid_file_url":
    case "target_not_absolute":
    case "not_regular_file":
    case "invalid_preview_path":
      return "chat.previewCards.localHtmlPreview.fileNotFound";
    case "not_html":
      return "chat.previewCards.localHtmlPreview.notHtml";
    case "remote_workspace":
      return "chat.previewCards.localHtmlPreview.remoteWorkspace";
    case "signing_unavailable":
    case "signing_failed":
    case "verification_failed":
    case "invalid_signed_url":
    default:
      return "chat.previewCards.localHtmlPreview.unavailable";
  }
}

export type LocalHtmlPreviewResult =
  | { ok: true; url: string }
  | { ok: false; code: string; messageId: string };

export interface SignedLocalHtmlPreviewOptions {
  platform: Pick<IPlatformService, "signBrowserPreviewUrl"> | null | undefined;
  workspaceRoot: string | undefined;
  /** `file://` URL 或绝对文件路径（main 统一校验并规范化）。 */
  fileUrl: string;
}

/**
 * 请求 main 为本地 HTML 签发 `witcode-html://` 预览地址。
 * 不抛异常：所有失败折叠成带错误码与文案 key 的结果，调用方据此显示明确提示。
 */
export async function resolveSignedLocalHtmlPreview(
  options: SignedLocalHtmlPreviewOptions,
): Promise<LocalHtmlPreviewResult> {
  const fail = (code: string): LocalHtmlPreviewResult => ({
    ok: false,
    code,
    messageId: localHtmlPreviewFailureMessageId(code),
  });
  const platform = options.platform;
  if (!platform || typeof platform.signBrowserPreviewUrl !== "function") {
    return fail("signing_unavailable");
  }
  const workspaceRoot = options.workspaceRoot?.trim();
  if (!workspaceRoot) {
    return fail("workspace_unavailable");
  }
  try {
    const result = await platform.signBrowserPreviewUrl({
      workspaceRoot,
      filePath: options.fileUrl,
    });
    if (result && result.success === true) {
      const url = typeof result.url === "string" ? result.url.trim() : "";
      // 只接受 main 签发的 witcode-html 地址；其他协议（含 file:）一律视为失败。
      return url && isSignedLocalPreviewUrl(url) ? { ok: true, url } : fail("invalid_signed_url");
    }
    const code =
      result && typeof result.code === "string" && result.code ? result.code : "signing_failed";
    return fail(code);
  } catch {
    return fail("signing_failed");
  }
}

/** 非 React 上下文（如 useAppPanels 回调）按当前界面语言格式化提示。 */
export function formatLocalizedAppMessage(messageId: string, locale?: Locale): string {
  const resolved = locale ?? readDocumentLocale();
  return (
    LOCALE_MESSAGES[resolved]?.[messageId] ??
    LOCALE_MESSAGES["en-US"]?.[messageId] ??
    LOCALE_MESSAGES[DEFAULT_LOCALE]?.[messageId] ??
    messageId
  );
}

function readDocumentLocale(): Locale {
  if (typeof document !== "undefined") {
    const lang = document.documentElement?.lang?.trim();
    if (lang && isLocale(lang)) return lang;
  }
  return DEFAULT_LOCALE;
}
