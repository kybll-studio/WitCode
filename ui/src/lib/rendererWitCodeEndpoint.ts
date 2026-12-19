import {
  buildRuntimeWitCodeEndpointUrls,
  WITCODE_ENV,
  type RuntimeWitCodeEndpointEnv,
} from "@witcode/shared";

interface RendererImportMetaEnv {
  VITE_WITCODE_BASE_URL?: string;
  VITE_WITCODE_ENDPOINT_ORIGIN?: string;
}

function readRendererImportMetaEnv(): RendererImportMetaEnv {
  return ((import.meta as ImportMeta & { env?: RendererImportMetaEnv }).env ??
    {}) as RendererImportMetaEnv;
}

export function createRendererWitCodeEndpointEnv(
  env: RendererImportMetaEnv = readRendererImportMetaEnv(),
): RuntimeWitCodeEndpointEnv {
  return {
    WITCODE_ENV,
    // UI 侧的 Coding Plan（外部 zcode-plan 域）占位 provider 以前只看 WITCODE_ENV，
    // 没有消费 Vite 注入的 base url，导致自定义测试域名时 renderer 和 host/service 可能不一致。
    WITCODE_BASE_URL: env.VITE_WITCODE_BASE_URL,
    WITCODE_ENDPOINT_ORIGIN: env.VITE_WITCODE_ENDPOINT_ORIGIN,
  };
}

export const RENDERER_WITCODE_ENDPOINT_URLS = buildRuntimeWitCodeEndpointUrls(
  createRendererWitCodeEndpointEnv(),
);
