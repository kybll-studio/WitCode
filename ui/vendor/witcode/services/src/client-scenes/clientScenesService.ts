import type { ApiClient } from "@witcode/shared";
import { readApiJson } from "../providers/api/apiJson.js";
import { WITCODE_CLIENT_SCENES_URL } from "../providers/api/apiEndpoints.js";
import type { ClientScenesResponse, IClientScenesService } from "./clientScenes.js";

export function createClientScenesService(dependencies: {
  apiClient: ApiClient;
}): IClientScenesService {
  return {
    list: () =>
      readApiJson<ClientScenesResponse>(dependencies.apiClient, WITCODE_CLIENT_SCENES_URL, {
        method: "GET",
      }),
  };
}
