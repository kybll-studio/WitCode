import type {
  ModelSelection,
  WitCodeAgentMcpServer,
  WitCodeAutomationScheduleRule,
  WitCodeMcpListMode,
} from "@witcode/shared";
import type { McpAppsAppToolCallResult, McpAppsAppToolDescriptor } from "@witcode/shared/mcp-apps";

export interface WitCodeAgentWorkspaceTarget {
  workspacePath: string;
  workspaceIdentity?: string;
  /** 远程 workspace 的运行时会话身份；只用于隔离/路由，不能替代 workspacePath。 */
  remoteSessionId?: string;
}

export interface WitCodeAgentPluginMutationTarget extends WitCodeAgentWorkspaceTarget {
  /** 仅 Host 观测使用；不会传给 CLI。 */
  telemetry?: {
    entry?:
      | "store_list"
      | "store_detail"
      | "side_pane_market"
      | "recommended_prompt"
      | "recommended_ui"
      | "component_settings";
    client_kind?: "desktop" | "mobile";
    trigger?: "user" | "automatic" | "dependency" | "restore" | "sync";
  };
}

export interface WitCodeAgentPluginViewParams extends WitCodeAgentWorkspaceTarget {
  configScope?: "user" | "workspace";
}

export interface WitCodeAgentListMcpServerStatusesParams extends WitCodeAgentWorkspaceTarget {
  mcpServers?: WitCodeAgentMcpServer[];
  mode?: WitCodeMcpListMode;
}

export interface WitCodeAgentAddPluginMarketplaceParams extends WitCodeAgentPluginMutationTarget {
  dryRun?: boolean;
  operationId?: string;
  source: string;
}

export interface WitCodeAgentRemovePluginMarketplaceParams extends WitCodeAgentPluginMutationTarget {
  marketplace: string;
}

export interface WitCodeAgentUpdatePluginMarketplaceParams extends WitCodeAgentPluginMutationTarget {
  marketplace?: string;
  operationId?: string;
}

export interface WitCodeAgentInstallPluginParams extends WitCodeAgentPluginMutationTarget {
  dryRun?: boolean;
  marketplace: string;
  operationId?: string;
  pluginName: string;
  scope?: "user" | "workspace";
}

export interface WitCodeAgentCancelPluginOperationParams {
  operationId: string;
}

export interface WitCodeAgentUninstallPluginParams extends WitCodeAgentPluginMutationTarget {
  marketplace?: string;
  pluginId?: string;
  pluginName?: string;
  removeCache?: boolean;
}

export interface WitCodeAgentUpdatePluginParams extends WitCodeAgentPluginMutationTarget {
  pluginId?: string;
  marketplace?: string;
}

export interface WitCodeAgentRestoreBuiltinPluginParams extends WitCodeAgentPluginMutationTarget {
  pluginId: string;
}

export interface WitCodeAgentConfigurePluginParams extends WitCodeAgentPluginMutationTarget {
  clearOptionKeys?: string[];
  dryRun?: boolean;
  options: Record<string, unknown>;
  pluginId: string;
  scope?: "user" | "workspace";
}

export interface WitCodeAgentResetPluginConfigParams extends WitCodeAgentPluginMutationTarget {
  pluginId: string;
  scope?: "user" | "workspace";
}

export interface WitCodeAgentValidatePluginParams extends WitCodeAgentWorkspaceTarget {
  marketplace?: string;
  pluginName?: string;
  source?: string;
}

export interface WitCodeAgentDescribePluginParams extends WitCodeAgentWorkspaceTarget {
  marketplace: string;
  pluginName: string;
}

export interface WitCodeAgentSetPluginEnabledParams extends WitCodeAgentPluginMutationTarget {
  enabled: boolean;
  operationId?: string;
  pluginId: string;
  scope?: "user" | "workspace";
}

/** 信任或撤销项目 `plugins.dirs` 声明的目录插件（docs/plugins/workspace-plugin-dir-trust.md）。 */
export interface WitCodeAgentSetWorkspacePluginTrustParams extends WitCodeAgentWorkspaceTarget {
  pluginRoot: string;
  declarationDigest: string;
  trusted: boolean;
}

// Plugin 对话引用 catalog：
// 带 sessionId → session-owned 冻结 catalog（必须路由到持有该 session 的 workspace client）；
// 不带 → workspace 当前 catalog（新建草稿 Picker）。
export interface WitCodeAgentPluginReferenceCatalogParams extends WitCodeAgentWorkspaceTarget {
  sessionId?: string;
}

// Composer Skill catalog：与 Plugin 引用相同，以 sessionId 区分 workspace 当前目录和
// resident Session runtime 快照；不参与 Settings 管理目录。
export interface WitCodeAgentSkillReferenceCatalogParams extends WitCodeAgentWorkspaceTarget {
  sessionId?: string;
}

/** 插件 UI：UI 发起的 `ui://` 资源读取。 */
export interface WitCodeAgentReadMcpResourceParams extends WitCodeAgentWorkspaceTarget {
  instance: import("@witcode/shared/mcp-apps").McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
  uri: string;
}

/** 插件 UI 页面发起的 `resources/read`；参数与 readMcpResource 同形，结果受 8 MiB 与 mimeType 白名单约束。 */
export type WitCodeAgentReadMcpResourceForUiParams = WitCodeAgentReadMcpResourceParams;

/** 插件 UI：UI 回调本插件工具；不进审批流，归属由 agent 侧 catalog fail closed。 */
export interface WitCodeAgentCallMcpToolForUiParams extends WitCodeAgentWorkspaceTarget {
  instance: import("@witcode/shared/mcp-apps").McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
  toolName: string;
  arguments?: Record<string, unknown>;
  /** 宿主生成的调用 id，配合 cancelMcpToolCallForUi。 */
  callId: string;
}
/** 插件 UI 页面发起的 resources/list、resources/templates/list、subscribe、unsubscribe。 */
export interface WitCodeAgentListMcpResourcesForUiParams extends WitCodeAgentWorkspaceTarget {
  instance: import("@witcode/shared/mcp-apps").McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
  cursor?: string;
}
/** App-Provided Tools：实例身份 = 会话 + 沙箱作用域 + 代际。 */
export interface WitCodeAgentAppToolInstanceForUiParams extends WitCodeAgentWorkspaceTarget {
  instance: import("@witcode/shared/mcp-apps").McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
  scopeId: string;
  generation: number;
}
export interface WitCodeAgentRegisterAppToolsForUiParams extends WitCodeAgentAppToolInstanceForUiParams {
  tools: McpAppsAppToolDescriptor[];
}
export interface WitCodeAgentAppToolCallForUiParams extends WitCodeAgentAppToolInstanceForUiParams {
  callId: string;
}
export interface WitCodeAgentResolveAppToolCallForUiParams extends WitCodeAgentAppToolCallForUiParams {
  result?: McpAppsAppToolCallResult;
  error?: { message: string };
}
export interface WitCodeAgentMcpResourceSubscriptionForUiParams extends WitCodeAgentWorkspaceTarget {
  instance: import("@witcode/shared/mcp-apps").McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
  scopeId: string;
  generation: number;
  uri: string;
}
export interface WitCodeAgentCancelMcpToolCallForUiParams extends WitCodeAgentWorkspaceTarget {
  instance: import("@witcode/shared/mcp-apps").McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
  callId: string;
}
export interface WitCodeAgentResolveSuggestedPluginReferenceParams extends WitCodeAgentWorkspaceTarget {
  stableId: string;
  operationId: string;
  clientMode: "desktop-continuous" | "web-remote-replayable";
  deliveryKind: "desktop-continuous" | "web-remote-replayable";
}

// ---- 定时任务(automation)管理参数 ----

export interface WitCodeAgentCreateAutomationParams extends WitCodeAgentWorkspaceTarget {
  projectId?: string | null;
  title: string;
  cronExpr: string;
  relativeDelayMinutes?: number;
  prompt: string;
  modelSelection?: ModelSelection;
  mode?: string;
  recurring?: boolean;
  maxRuns?: number;
  endAt?: number;
  scheduleRule?: WitCodeAutomationScheduleRule;
}

export interface WitCodeAgentUpdateAutomationParams extends WitCodeAgentWorkspaceTarget {
  automationId: string;
  title?: string;
  cronExpr?: string;
  prompt?: string;
  modelSelection?: ModelSelection | null;
  mode?: string | null;
  recurring?: boolean;
  maxRuns?: number | null;
  endAt?: number | null;
  scheduleRule?: WitCodeAutomationScheduleRule | null;
  scheduleEditedByUser?: boolean;
}

export interface WitCodeAgentAutomationIdParams extends WitCodeAgentWorkspaceTarget {
  automationId: string;
}

export interface WitCodeAgentSetAutomationEnabledParams extends WitCodeAgentWorkspaceTarget {
  automationId: string;
  enabled: boolean;
}

export interface WitCodeAgentDeleteAutomationRunParams extends WitCodeAgentWorkspaceTarget {
  runId: string;
}
