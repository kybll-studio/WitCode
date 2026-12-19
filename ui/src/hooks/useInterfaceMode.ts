import { useWitCodeStoreWithDefault } from "@/store/StoreProvider.js";

export function useIsOfficeMode(): boolean {
  return useWitCodeStoreWithDefault((state) => state.interfaceMode === "office", false);
}
