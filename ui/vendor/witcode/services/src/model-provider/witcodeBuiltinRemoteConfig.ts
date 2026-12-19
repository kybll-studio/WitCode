import { downloadWitCodeBuiltinRelease, type WitCodeBuiltinDownloadResult } from "@witcode/provider-node";
import type { ApiClient, WitCodeJwtTokenResolver } from "@witcode/shared";

export interface FetchWitCodeBuiltinRemoteReleaseOptions {
  readonly apiClient: ApiClient;
  readonly endpointOrigin: string;
  readonly appVersion: string;
  readonly platform: string;
  readonly signal?: AbortSignal;
  readonly resolveWitcodeJwtToken?: WitCodeJwtTokenResolver;
  readonly reuseUrl?: string;
}

/** Services 仅注入既有网络装配；URL、预算与 Release 校验由 provider-node 唯一实现。 */
export async function fetchWitCodeBuiltinRemoteRelease(
  options: FetchWitCodeBuiltinRemoteReleaseOptions,
): Promise<WitCodeBuiltinDownloadResult> {
  return downloadWitCodeBuiltinRelease({
    endpointOrigin: options.endpointOrigin,
    appVersion: options.appVersion,
    platform: options.platform,
    signal: options.signal,
    resolveWitcodeJwtToken: options.resolveWitcodeJwtToken,
    request: (url, init) => options.apiClient.request(url, init),
    ...(options.reuseUrl ? { reuseUrl: options.reuseUrl } : {}),
  });
}
