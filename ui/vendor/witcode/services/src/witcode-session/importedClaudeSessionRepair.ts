import type { WitCodeSessionStateSnapshot } from "@witcode/shared";
import { createServiceLogger } from "#src/logger/serviceLogger.js";
import { repairImportedClaudeSessionSnapshot } from "#src/session/claude-native/importedClaudeHistoryRepair.js";
import type { IWitCodeAgentService } from "#src/agent/agent.js";
import type {
  WitCodeSessionReadParams,
  WitCodeSessionResumeParams,
} from "#src/witcode-session/witcodeSession.js";

const logger = createServiceLogger("witcode-session-service");

export async function repairEmptyImportedClaudeSessionSnapshot(params: {
  agentService: IWitCodeAgentService;
  snapshot: WitCodeSessionStateSnapshot;
  target: WitCodeSessionResumeParams | WitCodeSessionReadParams;
}): Promise<WitCodeSessionStateSnapshot> {
  const repaired = await repairImportedClaudeSessionSnapshot({
    snapshot: params.snapshot,
    target: {
      workspacePath: params.target.workspacePath,
      workspaceIdentity: params.target.workspaceIdentity,
      taskId: params.target.sessionId,
      ...("mcpServers" in params.target && params.target.mcpServers
        ? { mcpServers: params.target.mcpServers }
        : {}),
    },
    createSession: (input) => params.agentService.createSession(input),
    onRepair: (history) => {
      logger.warn(
        undefined,
        `[witcode-session-service] Claude 导入 session 历史异常，按 ${history.source} 回填 taskId=${params.target.sessionId}`,
      );
    },
  });
  return repaired ?? params.snapshot;
}
