import { ServiceChannels } from "@witcode/shared";
import type {
  TraceId,
  WitCodeAgentMcpServer,
  WitCodeDeliveryKind,
  WitCodeMessageWithParts,
  ModelSelection,
  WitCodePermissionRequestParams,
  WitCodeProviderRuntimeHeadersRequestParams,
  WitCodeUserInputRequestParams,
  WitCodeUserInputResponse,
  WitCodeSessionInfo,
  WitCodeSessionImportHistory,
  WitCodeSessionEvent,
  WitCodeSessionMode,
  WitCodeSessionPersistence,
  WitCodeSessionStateSnapshot,
  WitCodeStateUpdatedNotification,
  WitCodeWorkspacePresentation,
} from "@witcode/shared";
import { createServiceDescriptor } from "#src/descriptors.js";
import type { ProviderRuntimeHeadersUiResponse } from "#src/agent/agent.js";

export interface WitCodeSessionWorkspaceTarget {
  workspacePath: string;
  workspaceIdentity?: string;
  remoteSessionId?: string;
}

export type WitCodeSessionReadWorkspacePresentationParams = WitCodeSessionWorkspaceTarget;

export interface WitCodeTaskTarget extends WitCodeSessionWorkspaceTarget {
  sessionId: string;
}

export interface WitCodeSessionCreateParams extends WitCodeSessionWorkspaceTarget {
  /** 仅导入事务使用的预分配 ID；普通新会话继续由 Agent 分配。 */
  sessionId?: string;
  sessionTraceId?: TraceId;
  parentSessionId?: string;
  mode?: WitCodeSessionMode;
  model?: ModelSelection;
  persistence?: WitCodeSessionPersistence;
  thoughtLevel?: string;
  mcpServers?: WitCodeAgentMcpServer[];
  importedHistory?: WitCodeSessionImportHistory;
}

export interface WitCodeSessionResumeParams extends WitCodeTaskTarget {
  model?: ModelSelection;
  thoughtLevel?: string;
  mcpServers?: WitCodeAgentMcpServer[];
  /**
   * 默认广播 resume 得到的历史快照，并让 shadow 订阅请求初始 snapshot。
   * 续聊发送前的 runtime 预恢复会关闭它，避免旧终态快照覆盖本地已开始的新输入运行态。
   */
  broadcastSnapshot?: boolean;
}

export interface WitCodeSessionListParams extends WitCodeSessionWorkspaceTarget {
  limit?: number;
}

export interface WitCodeSessionReadParams extends WitCodeTaskTarget {
  deliveryKind?: WitCodeDeliveryKind;
  messageLimit?: number;
  afterSeq?: number;
}

export interface WitCodeSessionMessagesParams extends WitCodeTaskTarget {
  afterMessageId?: string;
  limit?: number;
}

export interface WitCodeSessionEventsParams extends WitCodeTaskTarget {
  afterSeq?: number;
  limit?: number;
}

export interface WitCodeSessionSetModelParams extends WitCodeTaskTarget {
  model: ModelSelection;
  expectedRevision?: number;
  persistAsWorkspaceLastUsed?: boolean;
}

export interface WitCodeSessionSetThoughtLevelParams extends WitCodeTaskTarget {
  thoughtLevel?: string;
  expectedRevision?: number;
  persistAsWorkspaceLastUsed?: boolean;
}

export interface WitCodeSessionSetModeParams extends WitCodeTaskTarget {
  mode: WitCodeSessionMode;
  expectedRevision?: number;
}

export interface WitCodeSessionRespondProviderRuntimeHeadersParams extends WitCodeTaskTarget {
  requestId: string;
  response: ProviderRuntimeHeadersUiResponse;
}

export interface WitCodeSessionSubscribeParams extends WitCodeTaskTarget {
  deliveryKind: WitCodeDeliveryKind;
  afterSeq?: number;
  includeSnapshot?: boolean;
  eventCoalescing?: {
    mode: "background-summary";
    intervalMs?: number;
  };
}

export type WitCodeSessionServiceEvent =
  | { type: "session.event"; event: WitCodeSessionEvent }
  | { type: "state.updated"; notification: WitCodeStateUpdatedNotification }
  | { type: "permission.request"; request: WitCodePermissionRequestParams }
  | { type: "userInput.request"; request: WitCodeUserInputRequestParams }
  | {
      type: "userInput.response";
      requestId: string;
      response: WitCodeUserInputResponse;
    }
  | { type: "providerRuntimeHeaders.request"; request: WitCodeProviderRuntimeHeadersRequestParams }
  | { type: "snapshot"; snapshot: WitCodeSessionStateSnapshot };

export interface WitCodeSessionInitializeResult {
  available: boolean;
  workspaceKey: string;
  protocolName?: string;
  protocolVersion?: number;
  transportKind?: "stdio" | "websocket";
  reason?: string;
  reasonCode?: "provider_not_ready";
}

export interface WitCodeSessionWorkspaceRuntimeIdentity {
  generation: number;
  identity: string;
  processId?: number;
  workspaceKey: string;
}

export interface IWitCodeSessionService {
  initializeWorkspace(params: WitCodeSessionWorkspaceTarget): Promise<WitCodeSessionInitializeResult>;
  getWorkspaceRuntimeIdentity(
    params: WitCodeSessionWorkspaceTarget,
  ): Promise<WitCodeSessionWorkspaceRuntimeIdentity>;
  readWorkspacePresentation(
    params: WitCodeSessionReadWorkspacePresentationParams,
  ): Promise<WitCodeWorkspacePresentation>;
  createSession(params: WitCodeSessionCreateParams): Promise<WitCodeSessionStateSnapshot>;
  resumeSession(params: WitCodeSessionResumeParams): Promise<WitCodeSessionStateSnapshot>;
  listSessions(params: WitCodeSessionListParams): Promise<WitCodeSessionInfo[]>;
  readSession(params: WitCodeSessionReadParams): Promise<WitCodeSessionStateSnapshot>;
  readSessionMessages(params: WitCodeSessionMessagesParams): Promise<WitCodeMessageWithParts[]>;
  readSessionEvents(params: WitCodeSessionEventsParams): Promise<WitCodeSessionEvent[]>;
  promoteDeferredDraftSession(params: WitCodeTaskTarget): Promise<void>;
  closeSession(params: WitCodeTaskTarget): Promise<void>;
  closeDeferredDraftSession(params: WitCodeTaskTarget): Promise<boolean>;
  setModel(params: WitCodeSessionSetModelParams): Promise<WitCodeSessionStateSnapshot>;
  setThoughtLevel(params: WitCodeSessionSetThoughtLevelParams): Promise<WitCodeSessionStateSnapshot>;
  setMode(params: WitCodeSessionSetModeParams): Promise<WitCodeSessionStateSnapshot>;
  respondProviderRuntimeHeaders(
    params: WitCodeSessionRespondProviderRuntimeHeadersParams,
  ): Promise<void>;
  // M5 删波次 2：onDynamicSessionEvent（旧 session/subscribe 词表的 renderer 订阅面）
  // 已删除——v4 UI 走 agentService 的 conversation/sessions-index 帧通道，
  // 该方法在 renderer 侧已无任何调用者（grep packages/ui packages/desktop 为零）。
}

export const IWitCodeSessionService = createServiceDescriptor<IWitCodeSessionService>(
  ServiceChannels.WitCodeSession,
);
