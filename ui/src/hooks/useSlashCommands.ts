/**
 * WitCode Agent Slash Commands 便捷 hook
 *
 * 返回当前 workspace 下 Agent 广播的可用 slash commands 列表。
 */
import { useWitCodeSessionStore, selectWorkspaceWitCodeState } from "../store/witcodeSessionStore.js";

export function useSlashCommands(workspacePath: string, workspaceIdentity?: string) {
  return useWitCodeSessionStore(
    (state) => selectWorkspaceWitCodeState(state, workspacePath, workspaceIdentity).slashCommands,
  );
}
