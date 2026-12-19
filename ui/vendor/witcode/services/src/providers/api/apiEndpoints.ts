import { buildRuntimeWitCodeApiUrl, resolveZaiBusinessBaseUrl } from "@witcode/shared";

export const WITCODE_CLIENT_SCENES_URL = buildRuntimeWitCodeApiUrl(
  process.env,
  "/api/v1/client/scenes",
);

export const ZAI_API_HOST = resolveZaiBusinessBaseUrl(process.env);
