/**
 * 原生搜索聚合（WebSearchAggregate / SearchEngines）设置的前端纯逻辑。
 *
 * 真源是 crates/witcode-settings/src/setting/schema.rs：
 * - timeout 必须是 1000–60000 的整数，否则回退 15000；
 * - proxyMode 只能是 auto/off/manual，否则回退 auto；
 * - engines 只保留合法 id（去重保序），空列表回退默认 5 个；
 * - proxyUrl 仅 http/https、≤2048 字符、不含用户名/密码，空串表示清除。
 *
 * 这里不做 IO，方便在设置页、测试和保存 payload 构造中共用同一套归一规则。
 */
import {
  DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
  WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS,
  WEB_SEARCH_AGGREGATE_ENGINE_IDS,
  WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS,
  WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS,
  WEB_SEARCH_AGGREGATE_PROXY_MODES,
  WEB_SEARCH_AGGREGATE_PROXY_URL_MAX_CHARS,
  type WebSearchAggregateEngineId,
  type WebSearchAggregateProxyMode,
} from "@witcode/shared";

export type {
  WebSearchAggregateEngineId,
  WebSearchAggregateProxyMode,
};

export {
  DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
  WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS,
  WEB_SEARCH_AGGREGATE_ENGINE_IDS,
  WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS,
  WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS,
  WEB_SEARCH_AGGREGATE_PROXY_MODES,
  WEB_SEARCH_AGGREGATE_PROXY_URL_MAX_CHARS,
};

export type WebSearchAggregateValidationErrorId =
  | "settings.webSearchAggregateTimeoutError.integer"
  | "settings.webSearchAggregateTimeoutError.range"
  | "settings.webSearchAggregateProxyUrlError.invalidUrl"
  | "settings.webSearchAggregateProxyUrlError.invalidScheme"
  | "settings.webSearchAggregateProxyUrlError.tooLong"
  | "settings.webSearchAggregateProxyUrlError.controlChars"
  | "settings.webSearchAggregateProxyUrlError.credentials";

const CONTROL_CHARACTER_PATTERN = /[\u0000-\u001f\u007f-\u009f]/;
const ENGINE_ID_SET: ReadonlySet<string> = new Set(WEB_SEARCH_AGGREGATE_ENGINE_IDS);
const PROXY_MODE_SET: ReadonlySet<string> = new Set(WEB_SEARCH_AGGREGATE_PROXY_MODES);

export function isWebSearchAggregateEngineId(value: unknown): value is WebSearchAggregateEngineId {
  return typeof value === "string" && ENGINE_ID_SET.has(value);
}

export function isWebSearchAggregateProxyMode(
  value: unknown,
): value is WebSearchAggregateProxyMode {
  return typeof value === "string" && PROXY_MODE_SET.has(value);
}

/** 缺省/非法一律视为开启（Rust 默认 true）。 */
export function normalizeWebSearchAggregateEnabled(value: unknown): boolean {
  return value !== false;
}

/** 越界/非整数/缺省一律回退 15000ms（与 Rust parse 和 patch 行为一致）。 */
export function normalizeWebSearchAggregateTimeoutMs(value: unknown): number {
  return typeof value === "number" &&
    Number.isInteger(value) &&
    value >= WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS &&
    value <= WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS
    ? value
    : WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS;
}

export function normalizeWebSearchAggregateProxyMode(value: unknown): WebSearchAggregateProxyMode {
  return isWebSearchAggregateProxyMode(value) ? value : "auto";
}

export function normalizeWebSearchAggregateProxyUrl(value: unknown): string {
  return typeof value === "string" ? value.trim() : "";
}

/**
 * 只保留合法 id、去重并保持 Host 的规范顺序；空/全非法回退默认 5 个。
 * 注意：这是「已保存值」的归一，不是草稿归一（草稿允许为空，保存时才回退）。
 */
export function normalizeWebSearchAggregateEngines(
  value: unknown,
): WebSearchAggregateEngineId[] {
  if (!Array.isArray(value)) {
    return [...DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES];
  }
  const selected = new Set<string>();
  for (const item of value) {
    if (isWebSearchAggregateEngineId(item)) selected.add(item);
  }
  const engines = WEB_SEARCH_AGGREGATE_ENGINE_IDS.filter((id) => selected.has(id));
  return engines.length > 0 ? [...engines] : [...DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES];
}

/** 把引擎数组编码成可交给 useSettingsDraftField 的规范字符串（Host 顺序、逗号分隔）。 */
export function encodeWebSearchAggregateEngines(engines: readonly string[]): string {
  const selected = new Set(engines);
  return WEB_SEARCH_AGGREGATE_ENGINE_IDS.filter((id) => selected.has(id)).join(",");
}

/** 草稿解码：只接受合法 id，去重，按 Host 顺序；空串就是空选择。 */
export function decodeWebSearchAggregateEnginesDraft(raw: string): WebSearchAggregateEngineId[] {
  return decodeFromTokens(raw.split(","));
}

function decodeFromTokens(tokens: readonly unknown[]): WebSearchAggregateEngineId[] {
  const selected = new Set<string>();
  for (const token of tokens) {
    if (typeof token !== "string") continue;
    const id = token.trim();
    if (isWebSearchAggregateEngineId(id)) selected.add(id);
  }
  return WEB_SEARCH_AGGREGATE_ENGINE_IDS.filter((id) => selected.has(id));
}

/** 草稿归一：合法 id、去重、固定顺序；空选择保持空串，便于展示回退提示。 */
export function normalizeWebSearchAggregateEnginesDraft(raw: string): string {
  return encodeWebSearchAggregateEngines(decodeWebSearchAggregateEnginesDraft(raw));
}

/** 保存 payload：空选择回退默认 5 个，确保永远至少一个引擎。 */
export function resolveWebSearchAggregateEnginesForSave(
  raw: string,
): WebSearchAggregateEngineId[] {
  const engines = decodeWebSearchAggregateEnginesDraft(raw);
  return engines.length > 0 ? engines : [...DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES];
}

/** 勾选/取消一个引擎，返回新的草稿串。 */
export function toggleWebSearchAggregateEngineDraft(
  raw: string,
  id: WebSearchAggregateEngineId,
  checked: boolean,
): string {
  const selected = new Set(decodeWebSearchAggregateEnginesDraft(raw));
  if (checked) selected.add(id);
  else selected.delete(id);
  return encodeWebSearchAggregateEngines([...selected]);
}

/** 超时草稿校验：仅整数毫秒且在 1000–60000 内允许保存。 */
export function validateWebSearchAggregateTimeoutDraft(
  raw: string,
): WebSearchAggregateValidationErrorId | null {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) {
    return "settings.webSearchAggregateTimeoutError.integer";
  }
  const value = Number(trimmed);
  if (
    !Number.isSafeInteger(value) ||
    value < WEB_SEARCH_AGGREGATE_MIN_TIMEOUT_MS ||
    value > WEB_SEARCH_AGGREGATE_MAX_TIMEOUT_MS
  ) {
    return "settings.webSearchAggregateTimeoutError.range";
  }
  return null;
}

/** 手动代理地址草稿校验：空串表示清除；与 Rust validate_web_search_endpoint 对齐。 */
export function validateWebSearchAggregateProxyUrlDraft(
  raw: string,
): WebSearchAggregateValidationErrorId | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (Array.from(trimmed).length > WEB_SEARCH_AGGREGATE_PROXY_URL_MAX_CHARS) {
    return "settings.webSearchAggregateProxyUrlError.tooLong";
  }
  if (CONTROL_CHARACTER_PATTERN.test(trimmed)) {
    return "settings.webSearchAggregateProxyUrlError.controlChars";
  }
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return "settings.webSearchAggregateProxyUrlError.invalidUrl";
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    return "settings.webSearchAggregateProxyUrlError.invalidScheme";
  }
  if (!url.hostname) {
    return "settings.webSearchAggregateProxyUrlError.invalidUrl";
  }
  if (url.username !== "" || url.password !== "") {
    return "settings.webSearchAggregateProxyUrlError.credentials";
  }
  return null;
}