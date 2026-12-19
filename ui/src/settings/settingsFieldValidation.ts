// 与 crates/witcode-settings/src/setting/schema.rs 和 proxy.rs 对齐的字段级校验。
// 最终真源仍是 Rust schema；这里只做保存前的即时反馈，拦截明显非法值，
// 避免提交后由 Host 拒绝却只得到笼统的失败提示。
import type { AppSettings } from "@witcode/shared";

export const WEB_SEARCH_ENDPOINT_MAX_CHARS = 2048;
export const WEB_SEARCH_ENDPOINT_SETTING_KEY = "webSearchEndpoint";

const CONTROL_CHARACTER_PATTERN = /[\u0000-\u001f\u007f-\u009f]/;
const PROXY_SCHEMES = ["http", "https", "socks4", "socks4a", "socks5", "socks5h"] as const;

export type SettingsFieldValidationErrorId =
  | "settings.webSearchEndpointError.invalidUrl"
  | "settings.webSearchEndpointError.invalidScheme"
  | "settings.webSearchEndpointError.tooLong"
  | "settings.webSearchEndpointError.controlChars"
  | "settings.webSearchEndpointError.credentials"
  | "settings.httpProxyError.invalidUrl"
  | "settings.httpProxyError.unsupportedScheme"
  | "settings.httpProxyError.hasPathOrQuery"
  | "settings.httpProxyNoProxyError.invalid"
  | "settings.httpProxyCaCertPathError.invalid";

/** 空的 WebSearch endpoint 表示显式清除该键（WebSearch 保持 fail-closed）。 */
export function validateWebSearchEndpoint(raw: string): SettingsFieldValidationErrorId | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (Array.from(trimmed).length > WEB_SEARCH_ENDPOINT_MAX_CHARS) {
    return "settings.webSearchEndpointError.tooLong";
  }
  if (CONTROL_CHARACTER_PATTERN.test(trimmed)) {
    return "settings.webSearchEndpointError.controlChars";
  }
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return "settings.webSearchEndpointError.invalidUrl";
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    return "settings.webSearchEndpointError.invalidScheme";
  }
  if (!url.hostname) {
    return "settings.webSearchEndpointError.invalidUrl";
  }
  if (url.username !== "" || url.password !== "") {
    return "settings.webSearchEndpointError.credentials";
  }
  return null;
}

/** 对齐 proxy.rs 的 no_proxy 归一化：逗号或空白分隔，去空项后以逗号连接。 */
export function normalizeHttpProxyNoProxyDraft(raw: string): string {
  return raw
    .split(/[\s,]+/u)
    .map((token) => token.trim())
    .filter(Boolean)
    .join(",");
}

/**
 * 对齐 proxy.rs parse_proxy_url：无协议前缀时按 http:// 解析，仅支持
 * http/https/socks4/socks4a/socks5/socks5h，必须含主机，不允许路径/查询/片段。
 * 空值表示清除代理。
 */
export function validateHttpProxy(raw: string): SettingsFieldValidationErrorId | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (CONTROL_CHARACTER_PATTERN.test(trimmed)) {
    return "settings.httpProxyError.invalidUrl";
  }
  const candidate = trimmed.includes("://") ? trimmed : `http://${trimmed}`;
  let url: URL;
  try {
    url = new URL(candidate);
  } catch {
    return "settings.httpProxyError.invalidUrl";
  }
  const scheme = url.protocol.slice(0, -1).toLowerCase();
  if (!(PROXY_SCHEMES as readonly string[]).includes(scheme)) {
    return "settings.httpProxyError.unsupportedScheme";
  }
  if (!url.hostname) {
    return "settings.httpProxyError.invalidUrl";
  }
  if ((url.pathname !== "" && url.pathname !== "/") || candidate.includes("?") || candidate.includes("#")) {
    return "settings.httpProxyError.hasPathOrQuery";
  }
  return null;
}

function parseNoProxyPort(text: string): number | null {
  if (!/^\d+$/.test(text)) return null;
  const port = Number(text);
  if (!Number.isInteger(port) || port <= 0 || port > 65535) return null;
  return port;
}

function splitNoProxyHostPort(
  token: string,
): { host: string; port: number | null } | null {
  if (token.startsWith("[")) {
    const rest = token.slice(1);
    const end = rest.indexOf("]");
    if (end < 0) return null;
    const host = rest.slice(0, end);
    const remainder = rest.slice(end + 1);
    if (remainder === "") return { host, port: null };
    if (!remainder.startsWith(":")) return null;
    const port = parseNoProxyPort(remainder.slice(1));
    if (port === null) return null;
    return { host, port };
  }
  const colonCount = Array.from(token).filter((character) => character === ":").length;
  if (colonCount === 0 || colonCount > 1) {
    return { host: token, port: null };
  }
  const separator = token.indexOf(":");
  const host = token.slice(0, separator);
  const port = parseNoProxyPort(token.slice(separator + 1));
  if (port === null) return null;
  return { host, port };
}

function isIpv4Literal(host: string): boolean {
  const parts = host.split(".");
  if (parts.length !== 4) return false;
  return parts.every((part) => {
    if (!/^\d{1,3}$/.test(part)) return false;
    if (part.length > 1 && part.startsWith("0")) return false;
    const value = Number(part);
    return value >= 0 && value <= 255;
  });
}

function isIpv6Literal(host: string): boolean {
  if (!host.includes(":")) return false;
  try {
    new URL(`http://[${host}]/`);
    return true;
  } catch {
    return false;
  }
}

function isValidNoProxyToken(token: string): boolean {
  if (token === "*") return true;
  const split = splitNoProxyHostPort(token);
  if (!split) return false;
  const { host, port } = split;
  if (!host) return false;
  const slashIndex = host.indexOf("/");
  if (slashIndex >= 0) {
    const addressPart = host.slice(0, slashIndex);
    const prefixPart = host.slice(slashIndex + 1);
    if (port !== null || !addressPart || !prefixPart || prefixPart.includes("/")) {
      return false;
    }
    const isV4 = isIpv4Literal(addressPart);
    const isV6 = !isV4 && isIpv6Literal(addressPart);
    if (!isV4 && !isV6) return false;
    if (!/^\d{1,3}$/.test(prefixPart)) return false;
    const prefix = Number(prefixPart);
    return isV4 ? prefix <= 32 : prefix <= 128;
  }
  if (isIpv4Literal(host) || isIpv6Literal(host)) return true;
  let suffix = host.toLowerCase();
  if (suffix.startsWith("*.")) suffix = suffix.slice(2);
  else if (suffix.startsWith(".")) suffix = suffix.slice(1);
  if (!suffix) return false;
  if (suffix.startsWith(".") || suffix.endsWith(".") || suffix.includes("..")) return false;
  if (/[*\/:\[\]@]/.test(suffix)) return false;
  return true;
}

/** 对齐 proxy.rs parse_no_proxy：逐项校验 *、域名后缀、IPv4/IPv6、CIDR 与 host:port。 */
export function validateHttpProxyNoProxy(raw: string): SettingsFieldValidationErrorId | null {
  const normalized = normalizeHttpProxyNoProxyDraft(raw);
  if (!normalized) return null;
  for (const token of normalized.split(",")) {
    if (!isValidNoProxyToken(token)) {
      return "settings.httpProxyNoProxyError.invalid";
    }
  }
  return null;
}

/** 自定义 CA 路径可选；Rust schema 仅要求非空字符串，这里额外拦截控制字符。 */
export function validateHttpProxyCaCertPath(raw: string): SettingsFieldValidationErrorId | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (CONTROL_CHARACTER_PATTERN.test(trimmed)) {
    return "settings.httpProxyCaCertPathError.invalid";
  }
  return null;
}

/**
 * vendor 的 AppSettings TS 类型尚未声明 webSearchEndpoint（Rust schema 已接受该键），
 * 在 UI 边界内用交叉类型读写，避免修改不在本任务所有权内的共享包。
 */
export type SettingsWithWebSearchEndpoint = AppSettings & {
  webSearchEndpoint?: string;
};

export function readWebSearchEndpoint(settings: AppSettings | null | undefined): string {
  if (!settings) return "";
  const value = (settings as SettingsWithWebSearchEndpoint).webSearchEndpoint;
  return typeof value === "string" ? value : "";
}

export function buildWebSearchEndpointPatch(endpoint: string): Partial<AppSettings> {
  const patch: Partial<SettingsWithWebSearchEndpoint> = {
    [WEB_SEARCH_ENDPOINT_SETTING_KEY]: endpoint.trim(),
  };
  return patch;
}
