import { DEFAULT_WITCODE_ENDPOINT_ORIGIN } from "./witcodeEndpoint.js";

export const WITCODE_SOURCE_HEADERS = {
  "User-Agent": "WitCode/unknown",
  "HTTP-Referer": DEFAULT_WITCODE_ENDPOINT_ORIGIN,
  "X-Title": "Z Code@electron",
} as const;

export interface BuildWitCodeSourceHeadersFromContextOptions {
  appVersion?: string;
  arch?: string;
  clientLanguage?: string;
  clientTimezone?: string;
  deviceMid?: string;
  endpointOrigin?: string;
  osVersion?: string;
  platform?: string;
  releaseChannel?: string;
  sourceTitle?: string;
}

export function normalizeWitCodeSourceHeaderValue(value: string | undefined): string | undefined {
  const trimmed = value?.trim();
  if (!trimmed || !/^[\x20-\x7e]+$/.test(trimmed)) {
    return undefined;
  }
  return trimmed;
}

export function buildWitCodeSourceHeadersFromContext(
  options: BuildWitCodeSourceHeadersFromContextOptions = {},
): Record<string, string> {
  const appVersion = normalizeWitCodeSourceHeaderValue(options.appVersion);
  const arch = normalizeWitCodeSourceHeaderValue(options.arch);
  const clientLanguage = normalizeWitCodeSourceHeaderValue(options.clientLanguage) ?? "unknown";
  const clientTimezone = normalizeWitCodeSourceHeaderValue(options.clientTimezone) ?? "unknown";
  const deviceMid = normalizeWitCodeSourceHeaderValue(options.deviceMid);
  const endpointOrigin =
    normalizeWitCodeSourceHeaderValue(options.endpointOrigin) ?? DEFAULT_WITCODE_ENDPOINT_ORIGIN;
  const osVersion = normalizeWitCodeSourceHeaderValue(options.osVersion);
  const platform = normalizeWitCodeSourceHeaderValue(options.platform);
  const releaseChannel = normalizeWitCodeSourceHeaderValue(options.releaseChannel);
  const sourceTitle = normalizeWitCodeSourceHeaderValue(options.sourceTitle) ?? "electron";

  return {
    ...WITCODE_SOURCE_HEADERS,
    "HTTP-Referer": endpointOrigin,
    "User-Agent": `WitCode/${appVersion ?? "unknown"}`,
    ...(appVersion ? { "X-WitCode-App-Version": appVersion } : {}),
    "X-Title": `Z Code@${sourceTitle}`,
    ...(platform && arch ? { "X-Platform": `${platform}-${arch}` } : {}),
    ...(releaseChannel ? { "X-Release-Channel": releaseChannel } : {}),
    "X-Client-Language": clientLanguage,
    "X-Client-Timezone": clientTimezone,
    ...(platform ? { "X-Os-Category": normalizeOsCategory(platform) } : {}),
    ...(osVersion ? { "X-Os-Version": osVersion } : {}),
    ...(deviceMid ? { "X-Device-Mid": deviceMid } : {}),
  };
}

function normalizeOsCategory(platform: string): string {
  switch (platform) {
    case "darwin":
      return "macos";
    case "win32":
      return "windows";
    default:
      return "linux";
  }
}
