//! `witcode-agent` contract inventory and implementation status self-check.
//!
//! Method and event names are generated from
//! `contracts/witcode-4.2/service-channels.json` (channel `witcode-agent`,
//! 144 methods / 27 events, commit-aligned with WitCode v4.2.0).

use serde::Serialize;

/// Contract method names (144), in contract order.
pub const WITCODE_AGENT_METHODS: [&str; 144] = [
    "addPluginMarketplace",
    "attachmentAbortV4",
    "attachmentBeginV4",
    "attachmentChunkV4",
    "attachmentCommitV4",
    "attachmentPreviewSourceV4",
    "attachmentReadV4",
    "backgroundBashOutputV4",
    "callMcpToolForUi",
    "cancelMcpAppSampling",
    "cancelMcpToolCallForUi",
    "cancelPluginOperation",
    "claimAppToolCallForUi",
    "closeMcpUiInstance",
    "closeSession",
    "collectLocalRuntimeChildProcesses",
    "compactSession",
    "configurePlugin",
    "controlOffPeakExecutionV4",
    "conversationAttachmentReadV4",
    "conversationAttachmentStatV4",
    "conversationFileChangesV4",
    "conversationFileRewindPreviewV4",
    "conversationInputPredictionV4",
    "conversationPlansV4",
    "conversationRowsRangeV4",
    "conversationWorkflowRunArtifactDataV4",
    "conversationWorkflowRunArtifactReadV4",
    "conversationWorkflowRunArtifactsV4",
    "conversationWorkflowRunEventsV4",
    "conversationWorkflowRunNodeResultV4",
    "conversationWorkflowRunWorkspaceV4",
    "conversationWorkflowRunsV4",
    "createAutomation",
    "createSession",
    "deleteAutomation",
    "deleteAutomationRun",
    "deleteSavedWorkflow",
    "describePlugin",
    "disposeAll",
    "disposeWorkspace",
    "ensureSessionReady",
    "executeSessionDeletion",
    "findSavedWorkflowForRun",
    "generateWorkspaceText",
    "getAppUsageStats",
    "getContextComposition",
    "getPluginMentionItems",
    "getPluginReferenceCatalog",
    "getPluginsOverview",
    "getSavedWorkflow",
    "getSessionLifecycle",
    "getSkillReferenceCatalog",
    "getStorageStartupState",
    "getTaskTokenUsage",
    "getWorkspaceRuntimeIdentity",
    "goalSession",
    "grantWorkspaceHookTrust",
    "hasActiveCuaOperationTurn",
    "helloConversationV4",
    "initialize",
    "initializeConversationV4",
    "installPlugin",
    "listAllAutomations",
    "listAutomationRuns",
    "listAutomations",
    "listMcpResourceTemplatesForUi",
    "listMcpResourcesForUi",
    "listMcpServerStatuses",
    "listPluginUiSurfaces",
    "listPlugins",
    "listSavedWorkflowRuns",
    "listSavedWorkflows",
    "listSessionSubagents",
    "listSessions",
    "measureSessionData",
    "moveSavedWorkflow",
    "openMcpUiInstance",
    "prepareStorage",
    "previewSessionDeletion",
    "previewSessionDeletions",
    "purgeSessionData",
    "queryCommandResult",
    "queryConversationCommandsV4",
    "readMcpResource",
    "readMcpResourceForUi",
    "readSession",
    "readSessionDebug",
    "readSessionEvents",
    "readSessionMessages",
    "readWorkspacePresentation",
    "reconcileSessionsIndexV4",
    "recycleMcpUiInstance",
    "registerAppToolsForUi",
    "releaseSessionsUnderDirectory",
    "removePluginMarketplace",
    "resetPluginConfig",
    "resolveAppToolCallForUi",
    "resolveSuggestedPluginReference",
    "respondProviderRuntimeHeaders",
    "respondSessionRuntimePreferences",
    "restartAutomation",
    "restartSessionRuntime",
    "restoreBuiltinPlugin",
    "resumeSession",
    "resyncConversationV4",
    "resyncSessionsIndexV4",
    "resyncWorkspaceConfigV4",
    "runAutomationNow",
    "sampleMcpApp",
    "saveSavedWorkflowFromRun",
    "sendConversationCommandV4",
    "sendPrompt",
    "setAutomationEnabled",
    "setConnectionFlowStateV4",
    "setMode",
    "setModel",
    "setPluginEnabled",
    "setThoughtLevel",
    "setWorkspaceMcpTrust",
    "setWorkspacePluginTrust",
    "stopSessionRuntime",
    "subscribeConversationV4",
    "subscribeMcpResourceForUi",
    "subscribeSessionsIndexV4",
    "subscribeWorkspaceConfigV4",
    "supportsConversationQuoteComment",
    "supportsExtensionInputSource",
    "supportsWorktreeCwd",
    "syncAppRuntimePreferences",
    "syncDynamicWorkflowUserMode",
    "testModelConnectivity",
    "uninstallPlugin",
    "unregisterAppToolsForUi",
    "unsubscribeConversationV4",
    "unsubscribeMcpResourceForUi",
    "unsubscribeSessionsIndexV4",
    "unsubscribeWorkspaceConfigV4",
    "updateAutomation",
    "updatePlugin",
    "updatePluginMarketplace",
    "updateSavedWorkflowMeta",
    "validateMcpUiInstance",
    "validatePlugin",
];

/// Contract event names (27), in contract order.
pub const WITCODE_AGENT_EVENTS: [&str; 27] = [
    "onAgentRuntimeExited",
    "onAgentRuntimeLifecycle",
    "onAgentRuntimeRestarted",
    "onDynamicContextCompositionChanged",
    "onDynamicConversationFrame",
    "onDynamicConversationTelemetryFact",
    "onDynamicCuaPermissionObservation",
    "onDynamicLocalTtftFacts",
    "onDynamicMcpResourceSamples",
    "onDynamicMcpTelemetry",
    "onDynamicModelRequestMetrics",
    "onDynamicOffPeakLifecycle",
    "onDynamicPluginOperationProgress",
    "onDynamicPluginStartupDegraded",
    "onDynamicPluginUiToolResult",
    "onDynamicProcessResourceSample",
    "onDynamicProviderRuntimeHeadersRequest",
    "onDynamicRemoteConversationTelemetry",
    "onDynamicSessionEvent",
    "onDynamicSessionLifecycle",
    "onDynamicSessionRuntimePreferencesRequest",
    "onDynamicSessionsIndexFrame",
    "onDynamicStorageStartupState",
    "onDynamicToolExecResource",
    "onDynamicWorkspaceConfigFrame",
    "onDynamicWorkspaceProviderRuntimeHeadersCancelled",
    "onDynamicWorkspaceProviderRuntimeHeadersRequest",
];

/// Implementation status of a contract method or event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImplementationStatus {
    /// Real implementation on top of the native Rust crates (real data source /
    /// real delegation / real runtime execution).
    Full,
    /// Real data source with simplified semantics or a documented limitation.
    Approximate,
    /// Explicitly unhandled: the method is still dispatched (never `Method not
    /// found`) and returns a structured error explaining why.
    Unsupported,
}

impl ImplementationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Approximate => "approximate",
            Self::Unsupported => "unsupported",
        }
    }
}

/// One contract method with its functional group and implementation status.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodSpec {
    pub name: &'static str,
    pub group: &'static str,
    pub status: ImplementationStatus,
    pub note: &'static str,
}

const fn method_spec(
    name: &'static str,
    group: &'static str,
    status: ImplementationStatus,
    note: &'static str,
) -> MethodSpec {
    MethodSpec {
        name,
        group,
        status,
        note,
    }
}

/// Full per-method inventory (144 entries, contract order).
pub const METHOD_SPECS: [MethodSpec; 144] = [
    method_spec("addPluginMarketplace", "plugins", ImplementationStatus::Full, ""),
    method_spec("attachmentAbortV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("attachmentBeginV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("attachmentChunkV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("attachmentCommitV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("attachmentPreviewSourceV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("attachmentReadV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("backgroundBashOutputV4", "v4-conversation", ImplementationStatus::Full, "读取 WorkspaceAgentRuntime 共享 BackgroundTaskManager 的真实任务快照与落盘输出日志，校验 sessionId 归属（任务无归属 sessionId 时按 session_mismatch fail-closed），读取前按 8193 字节硬上限受限流读取，按 8192 字节 UTF-8 边界截断并返回 truncated/outputPath（仅返回本机日志文件名 basename，不暴露绝对路径），status stopped 映射 cancelled；未知任务/会话不匹配返回 unavailable，I/O 失败返回 read_failed"),
    method_spec("callMcpToolForUi", "mcp-plugin-ui", ImplementationStatus::Full, "经 plugin-ui hub 由 src-tauri/src/hub_peer.rs HostPluginUiExecutor 在宿主 HostMcpRuntime 执行；严格 plugin namespace + 插件 manifest 声明 + registerSandbox 账本 + agent validate_instance 复验；25s 超时/取消/重复 callId 拒绝；按用户决定不走 agent 审批流；无 executor 时 fail-closed unavailable"),
    method_spec("cancelMcpAppSampling", "mcp-plugin-ui", ImplementationStatus::Approximate, "先经 PluginUiBridgeService.validate_instance 校验实例/插件/服务端归属，再转发到 PluginUiSamplingService 的取消账本（账本数量与操作上限有界）；无采样执行后端时返回 unavailable；host 注入由并行任务提供（G4 sampling backend），本服务不修改 host 组装"),
    method_spec("cancelMcpToolCallForUi", "mcp-plugin-ui", ImplementationStatus::Full, "cancelToolCall 通知由 HostPluginUiExecutor 消费，仅取消 scope 完全匹配的活跃调用；幂等"),
    method_spec("cancelPluginOperation", "plugins", ImplementationStatus::Full, ""),
    method_spec("claimAppToolCallForUi", "mcp-plugin-ui", ImplementationStatus::Approximate, "转发到 PluginUiAppToolsService 认领状态机；原生 host 未接入模型侧工具调用入口，不存在可认领的 pending 调用；host 注入由并行任务提供"),
    method_spec("closeMcpUiInstance", "mcp-plugin-ui", ImplementationStatus::Full, "直连 agent 侧登记表清除实例，不经 hub，host executor 账本无法观测（既有缺口，后续需 hub 通知/closeInstance 路径）"),
    method_spec("closeSession", "session", ImplementationStatus::Full, ""),
    method_spec("collectLocalRuntimeChildProcesses", "capabilities", ImplementationStatus::Full, ""),
    method_spec("compactSession", "session", ImplementationStatus::Approximate, "真实调用 WorkspaceAgentRuntime.run_compact（frozen 模型摘要请求、历史替换、compact_* 事件）；原生 runtime 无操作队列：运行中重复压缩返回 compact.state=already_running，普通 turn 运行中返回 activeTurn 结构化错误；未实现 upstream restoreWarning 与持久命令事实"),
    method_spec("configurePlugin", "plugins", ImplementationStatus::Full, ""),
    method_spec("controlOffPeakExecutionV4", "v4-conversation", ImplementationStatus::Full, "原生 host 内置 off-peak 执行控制器：claim 排队任务（OffPeakTaskService 快照/Running/续票 CAS/终态），以 AgentTurnRequest::new_off_peak + run_off_peak_turn 真实执行并发出生命周期事件；control 严格校验 replace_ticket/cancel（requestAuth 校验后丢弃、不落日志不持久化；原生 runtime 仍使用 host provider 凭据），未知/不匹配/过期 execution 返回 {accepted:false}，续票超时按 OFF_PEAK_TICKET_EXPIRED_MARKER 诚实失败"),
    method_spec("conversationAttachmentReadV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("conversationAttachmentStatV4", "v4-attachments", ImplementationStatus::Full, ""),
    method_spec("conversationFileChangesV4", "v4-conversation", ImplementationStatus::Approximate, "校验 baseLogEpoch/baseRevision/target(proto.stale*) 后，按目标行所属 turn 过滤并仅统计成功 Write/Edit 工具调用近似推导路径与增删行数；无真实文件 diff/checkpoint 存储，patches 恒为空"),
    method_spec("conversationFileRewindPreviewV4", "v4-conversation", ImplementationStatus::Approximate, "校验 baseLogEpoch/baseRevision/target 与 rewind 可用性后按目标行所属 turn 推导文件；原生 host 无 CLI checkpoint/文件快照存储（工具写入链未创建 checkpoint，也无 rewind 应用接口），safeFiles 为空并逐项标记 checkpoint_missing"),
    method_spec("conversationInputPredictionV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("conversationPlansV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("conversationRowsRangeV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("conversationWorkflowRunArtifactDataV4", "v4-workflow-runs", ImplementationStatus::Unsupported, "原生 host 无动态工作流执行引擎与制品存储（session 库无 dwf_artifact 表，仅 dwf_run/dwf_event/dwf_node/dwf_actor）；返回明确错误；需执行引擎写入并持久化制品日志"),
    method_spec("conversationWorkflowRunArtifactReadV4", "v4-workflow-runs", ImplementationStatus::Unsupported, "原生 host 无动态工作流执行引擎与制品内容存储（仅有 journal 表，无制品字节读取端）；返回明确错误"),
    method_spec("conversationWorkflowRunArtifactsV4", "v4-workflow-runs", ImplementationStatus::Unsupported, "原生 host 无动态工作流执行引擎与制品清单存储（session 库无 dwf_artifact 表）；返回明确错误"),
    method_spec("conversationWorkflowRunEventsV4", "v4-workflow-runs", ImplementationStatus::Approximate, "读取 session 库真实 CLI journal 表 dwf_event（校验 session 属于 workspace_target、parent_session_id 缺失/为空拒绝、runId/session 归属，afterSequence 严格递增，limit≤500 且页字节上限 4MiB），SQL 先按 BLOB 长度限制载荷、超限事件返回 truncated 占位符并保持 hasMore 分页，解析 payload_json 对象并跳过残缺行；原生 host 无工作流执行引擎写入 journal 事件"),
    method_spec("conversationWorkflowRunNodeResultV4", "v4-workflow-runs", ImplementationStatus::Unsupported, "session 库有 dwf_node 表但原生 host 无工作流执行引擎写入节点结果，也无有界节点结果读取/裁剪实现；返回明确错误；需执行引擎与节点结果存储"),
    method_spec("conversationWorkflowRunWorkspaceV4", "v4-workflow-runs", ImplementationStatus::Unsupported, "原生 host 无动态工作流执行引擎与工作区 transcript 投影/存储；返回明确错误"),
    method_spec("conversationWorkflowRunsV4", "v4-workflow-runs", ImplementationStatus::Approximate, "校验 session 属于 workspace_target 后读取 session 库真实 CLI journal 表 dwf_run（parent_session_id=sessionId，time_updated DESC，limit 1..64 默认 20），映射 status/stopReason/failureCode/failureMessage/resumedFrom/supersededBy/label/updatedAt；原生 host 无工作流执行/恢复引擎，resumable 恒为 false"),
    method_spec("createAutomation", "automations", ImplementationStatus::Full, ""),
    method_spec("createSession", "session", ImplementationStatus::Full, ""),
    method_spec("deleteAutomation", "automations", ImplementationStatus::Full, ""),
    method_spec("deleteAutomationRun", "automations", ImplementationStatus::Full, ""),
    method_spec("deleteSavedWorkflow", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("describePlugin", "plugins", ImplementationStatus::Full, ""),
    method_spec("disposeAll", "session", ImplementationStatus::Full, ""),
    method_spec("disposeWorkspace", "session", ImplementationStatus::Full, ""),
    method_spec("ensureSessionReady", "session", ImplementationStatus::Full, ""),
    method_spec("executeSessionDeletion", "storage", ImplementationStatus::Approximate, "按 revision 校验后释放已加载会话、清理本机受管附件/CLI 存储目录并硬删除本机 session SQLite 行；不实现 CLI owned-tree 制品保留/引用扫描、session_purge 收据与跨进程运行占用检测"),
    method_spec("findSavedWorkflowForRun", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("generateWorkspaceText", "assistant-utilities", ImplementationStatus::Full, "使用 witcode-provider ProviderClient 按 selection 真实调用模型并汇总 text/toolCalls/finishReason/usage"),
    method_spec("getAppUsageStats", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("getContextComposition", "v4-conversation", ImplementationStatus::Full, "runtime 在每次 model_request 按 11 类协议顺序计算真实上下文组成（sections/tool schemas/messages 的 chars 与 estimated token 及每类条目，items 按 token 降序≤50 且名字截断 200），service 记录最新组成并附带 model_complete 的真实 providerInputTokens/providerContextTokens 与会话 contextWindow；无请求记录时回退快照消息估算"),
    method_spec("getPluginMentionItems", "plugins", ImplementationStatus::Full, "校验插件在 user 视图已启用且清单声明 composer.mention tool 后，委托 HostMentionToolBackend 经 session 频道调用会话工具；无会话 peer 返回 session-unavailable，items 按上游严格 schema 校验"),
    method_spec("getPluginReferenceCatalog", "plugins", ImplementationStatus::Full, "委托 witcode-extensions plugin-management；带 sessionId 时 fail-closed 返回 Session not found 错误"),
    method_spec("getPluginsOverview", "plugins", ImplementationStatus::Full, ""),
    method_spec("getSavedWorkflow", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("getSessionLifecycle", "session", ImplementationStatus::Full, ""),
    method_spec("getSkillReferenceCatalog", "mcp-plugin-ui", ImplementationStatus::Full, ""),
    method_spec("getStorageStartupState", "storage", ImplementationStatus::Approximate, "返回本服务 prepareStorage 记录/广播的 generation 与就绪状态；witcode-storage 打开数据库时自动迁移，无独立迁移进度/失败查询 API"),
    method_spec("getTaskTokenUsage", "v4-conversation", ImplementationStatus::Full, "由真实 model_complete 事件累计 input/output/total/reasoning/cache write/cache read tokens 及按 querySource 聚合的 inputBaselineBySource，modelRequestCount/modelErrorCount 来自真实模型事件；无事件时回退 V4 快照 cumulative usage"),
    method_spec("getWorkspaceRuntimeIdentity", "session", ImplementationStatus::Full, ""),
    method_spec("goalSession", "assistant-utilities", ImplementationStatus::Full, "支持 show/set/replace/pause/resume/clear、objective 与 expectedRevision 原子 CAS 校验（锁内对比 V4 snapshot.revision）；目标持久化到 session 库 witcode_agent_goals 并经原子分配 seq 的 target_changed 事件投影到 V4 snapshot.goal，持久化/投影失败返回明确错误并补偿回滚，updatedAt 读取自持久化记录且 show/pause 不重置，冷恢复后自动回放，返回真实会话快照与 startedTurn:false"),
    method_spec("grantWorkspaceHookTrust", "mcp-plugin-ui", ImplementationStatus::Full, "校验 64 位小写 hex digest 后委托 witcode-assets HooksService::grant_workspace_hook_trust：重新发现 canonical workspace hook bundle、校验 bundleDigest/hookDeclarationDigest/脚本状态并持久化 workspace-hook-trust-v1.json，返回 accepted/reasonCode"),
    method_spec("hasActiveCuaOperationTurn", "capabilities", ImplementationStatus::Full, ""),
    method_spec("helloConversationV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("initialize", "session", ImplementationStatus::Full, ""),
    method_spec("initializeConversationV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("installPlugin", "plugins", ImplementationStatus::Full, ""),
    method_spec("listAllAutomations", "automations", ImplementationStatus::Full, ""),
    method_spec("listAutomationRuns", "automations", ImplementationStatus::Full, ""),
    method_spec("listAutomations", "automations", ImplementationStatus::Full, ""),
    method_spec("listMcpResourceTemplatesForUi", "mcp-plugin-ui", ImplementationStatus::Full, ""),
    method_spec("listMcpResourcesForUi", "mcp-plugin-ui", ImplementationStatus::Full, ""),
    method_spec("listMcpServerStatuses", "mcp-plugin-ui", ImplementationStatus::Approximate, "返回上游严格快照（status/workspaceTrust/transport/toolCount/updatedAt 等）；mode=status 只读现存 runtime 或已保存配置，不创建 runtime、不启动服务器；mode=connect（默认）懒启动并返回实时状态；connect 模式不支持自定义 mcpServers 探测参数（status 模式忽略该参数）"),
    method_spec("listPluginUiSurfaces", "plugins", ImplementationStatus::Full, "从 PluginStore 插件清单提取 manifest.ui.surfaces，仅返回 enabled 且 package_status 为空、server 已在 declared_mcp_server_names 声明的表面；server 归一化为 namespaced plugin:<pluginId>:<short>，校验 id≤128、resourceUri≤2048 与 title 形状"),
    method_spec("listPlugins", "plugins", ImplementationStatus::Full, ""),
    method_spec("listSavedWorkflowRuns", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("listSavedWorkflows", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("listSessionSubagents", "assistant-utilities", ImplementationStatus::Full, "映射 V4 snapshot.subagents 投影的 running/ended/childSessionIds 并按严格 schema 输出（title/subagentType 空值回退、时间戳过滤负值）；ended 按最新在前分页，支持 endedLimit 1..100 默认 20 与不透明 endedCursor/nextCursor，total 取投影 endedTotal"),
    method_spec("listSessions", "session", ImplementationStatus::Full, ""),
    method_spec("measureSessionData", "storage", ImplementationStatus::Approximate, "统计本机 session SQLite 树内会话的受管附件/CLI 存储(curated dirs)/模型 IO 文件字节数，以及 project_memory_folder 真实目录字节数；不统计 CLI owned-tree 之外的制品引用与 git checkpoint 目录"),
    method_spec("moveSavedWorkflow", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("openMcpUiInstance", "mcp-plugin-ui", ImplementationStatus::Full, "委托 witcode-plugin-ui PluginUiBridgeService::prepare_sandbox 并返回 McpAppInstance；默认无后端时返回明确 unavailable 错误；open_instance 直连 agent 登记表，registerSandbox 成功响应后 host executor 才写 hub 实例账本"),
    method_spec("prepareStorage", "storage", ImplementationStatus::Approximate, "创建数据/CLI 存储目录并记录、广播 checking→ready 就绪状态；真实 SQLite 迁移由 witcode-storage 在打开时执行"),
    method_spec("previewSessionDeletion", "storage", ImplementationStatus::Approximate, "基于本机 session SQLite 递归树统计受管文件/附件数量与字节数，检查本进程 active_turns（running）与 not-found；forks/retainedArtifacts 恒为空，不做 CLI owned-tree 制品引用扫描、session_purge 收据或跨进程占用检测"),
    method_spec("previewSessionDeletions", "storage", ImplementationStatus::Approximate, "批量逐项调用本机 previewSessionDeletion，单项失败返回 error.code"),
    method_spec("purgeSessionData", "storage", ImplementationStatus::Approximate, "硬删除本机 session SQLite 关联行与受管附件/CLI 文件目录，并计算/删除 project_memory_folder；运行中会话保留 kept=running，不处理跨进程占用与制品引用保留"),
    method_spec("queryCommandResult", "session", ImplementationStatus::Full, "支持上游 params.key {sessionId?, commandId} 与顶层兼容字段，委托 InMemoryRuntime.query_commands 返回 CommandAck 或 unknown"),
    method_spec("queryConversationCommandsV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("readMcpResource", "mcp-plugin-ui", ImplementationStatus::Full, "委托 witcode-plugin-ui PluginUiBridgeService::read_resource 并返回 contents；默认无后端时返回明确 unavailable 错误"),
    method_spec("readMcpResourceForUi", "mcp-plugin-ui", ImplementationStatus::Full, ""),
    method_spec("readSession", "session", ImplementationStatus::Full, ""),
    method_spec("readSessionDebug", "v4-conversation", ImplementationStatus::Full, "由真实 model_request/model_streaming/model_complete/model_error 事件采集：rounds（上限 200，记录 usage/hitRate/首流式输出起的 generationDurationMs 与同源 tokensPerSecond）、networkEntries（上限 100，started/completed/failed，带 durationMs/retryable/message）、cache 聚合（hitRateRequestCount/totalInputTokens/totalCacheReadTokens/hitRate）；无 provider 头采集，headers 为空且计数为 0"),
    method_spec("readSessionEvents", "session", ImplementationStatus::Full, ""),
    method_spec("readSessionMessages", "session", ImplementationStatus::Full, "委托 witcode-session 并从同一 SQLite message 表补全 agent 写入的消息正文 parts"),
    method_spec("readWorkspacePresentation", "session", ImplementationStatus::Full, ""),
    method_spec("reconcileSessionsIndexV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("recycleMcpUiInstance", "mcp-plugin-ui", ImplementationStatus::Full, "经 hub/WebView 沙箱回收；成功 true 时 HostPluginUiExecutor 移除 hub 实例账本、取消活跃 callTool、清理订阅；agent 侧登记表未同步清理（缺口）"),
    method_spec("registerAppToolsForUi", "mcp-plugin-ui", ImplementationStatus::Approximate, "转发到 PluginUiAppToolsService 注册表并返回 exposed 工具；原生 host 未注入 apply_tools 后端，工具不会同步到会话模型；host 注入由并行任务提供"),
    method_spec("releaseSessionsUnderDirectory", "storage", ImplementationStatus::Full, "匹配 process session_service 中已加载且目录归属目标路径树的会话，活跃 turn 会话进入 busy，其余真实 close_session 并置 lifecycle unloaded，返回 released/busy"),
    method_spec("removePluginMarketplace", "plugins", ImplementationStatus::Full, ""),
    method_spec("resetPluginConfig", "plugins", ImplementationStatus::Full, ""),
    method_spec("resolveAppToolCallForUi", "mcp-plugin-ui", ImplementationStatus::Approximate, "转发到 PluginUiAppToolsService 回填状态机；原生 host 未接入模型侧工具调用入口，通常返回 accepted:false；host 注入由并行任务提供"),
    method_spec("resolveSuggestedPluginReference", "plugins", ImplementationStatus::Full, ""),
    method_spec("respondProviderRuntimeHeaders", "session", ImplementationStatus::Full, "校验本机 pending 请求表后确认；无外部 CLI 发起方，可由公开注入 API 产生 pending 请求"),
    method_spec("respondSessionRuntimePreferences", "session", ImplementationStatus::Full, "校验本机 pending 请求表后记录偏好；无外部 CLI 发起方，可由公开注入 API 产生 pending 请求"),
    method_spec("restartAutomation", "automations", ImplementationStatus::Full, ""),
    method_spec("restartSessionRuntime", "session", ImplementationStatus::Full, ""),
    method_spec("restoreBuiltinPlugin", "plugins", ImplementationStatus::Full, ""),
    method_spec("resumeSession", "session", ImplementationStatus::Full, ""),
    method_spec("resyncConversationV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("resyncSessionsIndexV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("resyncWorkspaceConfigV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("runAutomationNow", "automations", ImplementationStatus::Full, ""),
    method_spec("sampleMcpApp", "mcp-plugin-ui", ImplementationStatus::Approximate, "先经 PluginUiBridgeService.validate_instance 校验实例/插件/服务端归属，再转发到 PluginUiSamplingService（操作账本/并发上限/超时/取消完整，账本 LRU 与总操作数有界）；原生 host 组装未注入采样执行后端，默认返回明确 unavailable 错误；host 注入由并行任务提供（G4 sampling backend）"),
    method_spec("saveSavedWorkflowFromRun", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("sendConversationCommandV4", "v4-conversation", ImplementationStatus::Full, "sendText/sendGoalCommand/createSession/compact 由 WorkspaceAgentRuntime 真实驱动（compact 用提交时冻结的 modelSelection 发起真实摘要压缩，生命周期由 compact_started/compact_boundary/compact_completed/compact_failed 事件上报）；重复压缩 rejected compactOperationLock，turn 运行中 rejected activeTurn（原生无命令队列）；其余命令委托 InMemoryRuntime.dispatch_command"),
    method_spec("sendPrompt", "session", ImplementationStatus::Full, "同步驱动 WorkspaceAgentRuntime 完整 turn 并在后台/实时推送 V4 帧"),
    method_spec("setAutomationEnabled", "automations", ImplementationStatus::Full, ""),
    method_spec("setConnectionFlowStateV4", "v4-conversation", ImplementationStatus::Approximate, "仅校验并记录本机连接流控状态，原生传输层无饱和背压实现"),
    method_spec("setMode", "session", ImplementationStatus::Full, ""),
    method_spec("setModel", "session", ImplementationStatus::Full, ""),
    method_spec("setPluginEnabled", "plugins", ImplementationStatus::Full, ""),
    method_spec("setThoughtLevel", "session", ImplementationStatus::Full, ""),
    method_spec("setWorkspaceMcpTrust", "mcp-plugin-ui", ImplementationStatus::Full, ""),
    method_spec("setWorkspacePluginTrust", "plugins", ImplementationStatus::Full, ""),
    method_spec("stopSessionRuntime", "session", ImplementationStatus::Full, ""),
    method_spec("subscribeConversationV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("subscribeMcpResourceForUi", "mcp-plugin-ui", ImplementationStatus::Full, "由 HostPluginUiExecutor 执行；按 (workspace_key, serverName, uri) + subscriber 引用计数；不支持订阅→mcp_ui_resource_subscribe_unsupported；watcher 经 plugin_ui_resource_updated→pluginUi.resourceUpdated 投递"),
    method_spec("subscribeSessionsIndexV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("subscribeWorkspaceConfigV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("supportsConversationQuoteComment", "capabilities", ImplementationStatus::Full, ""),
    method_spec("supportsExtensionInputSource", "capabilities", ImplementationStatus::Full, ""),
    method_spec("supportsWorktreeCwd", "capabilities", ImplementationStatus::Full, ""),
    method_spec("syncAppRuntimePreferences", "plugins", ImplementationStatus::Approximate, "仅在本机 InnerState 记录应用运行时偏好；原生 host 无常驻外部 agent 进程可转发，in-process runtime 尚未消费这些运行时偏好"),
    method_spec("syncDynamicWorkflowUserMode", "plugins", ImplementationStatus::Approximate, "仅在本机 InnerState 记录动态工作流模式开关；原生 host 无动态工作流执行引擎消费该模式"),
    method_spec("testModelConnectivity", "assistant-utilities", ImplementationStatus::Full, "读取 params.selection（兼容旧字段）并调用 witcode-provider-services run_connectivity_test；失败转换为结构化 RPC 错误"),
    method_spec("uninstallPlugin", "plugins", ImplementationStatus::Full, ""),
    method_spec("unregisterAppToolsForUi", "mcp-plugin-ui", ImplementationStatus::Approximate, "转发到 PluginUiAppToolsService 注册表；原生 host 未注入 apply_tools/publish_call 后端，无法向会话模型同步撤回；host 注入由并行任务提供"),
    method_spec("unsubscribeConversationV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("unsubscribeMcpResourceForUi", "mcp-plugin-ui", ImplementationStatus::Full, "同上；最后一个订阅者退订才调用 McpManager::unsubscribe_resource；幂等"),
    method_spec("unsubscribeSessionsIndexV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("unsubscribeWorkspaceConfigV4", "v4-conversation", ImplementationStatus::Full, ""),
    method_spec("updateAutomation", "automations", ImplementationStatus::Full, ""),
    method_spec("updatePlugin", "plugins", ImplementationStatus::Full, ""),
    method_spec("updatePluginMarketplace", "plugins", ImplementationStatus::Full, ""),
    method_spec("updateSavedWorkflowMeta", "saved-workflows", ImplementationStatus::Full, ""),
    method_spec("validateMcpUiInstance", "mcp-plugin-ui", ImplementationStatus::Full, "agent 侧登记表/scope 复验入口，host executor 在每次执行前直连调用（不经 hub）"),
    method_spec("validatePlugin", "plugins", ImplementationStatus::Full, ""),
];

/// Event implementation status.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSpec {
    pub name: &'static str,
    pub status: ImplementationStatus,
    pub note: &'static str,
}

/// Full per-event inventory (27 entries, contract order).
pub const EVENT_SPECS: [EventSpec; 27] = [
    EventSpec { name: "onAgentRuntimeExited", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 为进程内运行时，不产生子进程退出事件（不伪造）" },
    EventSpec { name: "onAgentRuntimeLifecycle", status: ImplementationStatus::Full, note: "在 initialize/dispose/restart/故障时推送 available/unavailable 生命周期事件" },
    EventSpec { name: "onAgentRuntimeRestarted", status: ImplementationStatus::Full, note: "在 restartSessionRuntime/restartAutomation 触发运行时换代时推送 {workspaceKey}" },
    EventSpec { name: "onDynamicContextCompositionChanged", status: ImplementationStatus::Full, note: "订阅有效；真实 model_request（composition 更新）与 model_complete（provider tokens 更新）以及 turn/compact 结束时按会话推送 {sessionId, revision}，revision 每会话单调递增" },
    EventSpec { name: "onDynamicConversationFrame", status: ImplementationStatus::Full, note: "wire frame 完整投递：订阅 ack 后发送 initial 帧，后台 pump 发送 online 增量帧，resync 发送 recovery 帧" },
    EventSpec { name: "onDynamicConversationTelemetryFact", status: ImplementationStatus::Approximate, note: "可订阅/按工作区过滤；原生 host 暂不产生该严格 schema 遥测事实（不伪造）" },
    EventSpec { name: "onDynamicCuaPermissionObservation", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无 CUA 子系统，不产生事件" },
    EventSpec { name: "onDynamicLocalTtftFacts", status: ImplementationStatus::Approximate, note: "可订阅/按工作区过滤；原生 host 暂不产生本地 TTFT 校准事实（不伪造）" },
    EventSpec { name: "onDynamicMcpResourceSamples", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无 MCP 资源采样器，不产生事件" },
    EventSpec { name: "onDynamicMcpTelemetry", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无 MCP 遥测采集，不产生事件" },
    EventSpec { name: "onDynamicModelRequestMetrics", status: ImplementationStatus::Approximate, note: "可订阅/按工作区过滤；原生 host 暂不产生严格 schema 的模型请求指标事件（不伪造）" },
    EventSpec { name: "onDynamicOffPeakLifecycle", status: ImplementationStatus::Approximate, note: "由原生 off-peak 执行控制器真实产生 state_changed(running_idle/waiting_ticket/completed/cancelled)、ticket_needed、ticket_released、completed 并经 session→workspace 映射按工作区过滤；未自动触发 user_takeover / running_user / waiting_background（不伪造）" },
    EventSpec { name: "onDynamicPluginOperationProgress", status: ImplementationStatus::Full, note: "委托 witcode-extensions plugin-management 的 onDynamicPluginOperationProgress（按 operationId 过滤）" },
    EventSpec { name: "onDynamicPluginStartupDegraded", status: ImplementationStatus::Approximate, note: "可订阅/按工作区过滤；原生 host 不启动外部插件宿主进程，不产生事件" },
    EventSpec { name: "onDynamicPluginUiToolResult", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无插件 UI 工具结果后端，不产生事件；G2 新增资源更新复用既有 v4 事件 plugin_ui_resource_updated→pluginUi.resourceUpdated，不是该事件" },
    EventSpec { name: "onDynamicProcessResourceSample", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无子进程资源采样器，不产生事件" },
    EventSpec { name: "onDynamicProviderRuntimeHeadersRequest", status: ImplementationStatus::Approximate, note: "可订阅/按会话过滤/补投 pending 请求；原生 host 无外部 CLI 发起方，可由公开注入 API 产生待响应请求" },
    EventSpec { name: "onDynamicRemoteConversationTelemetry", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无远程遥测中继，不产生事件" },
    EventSpec { name: "onDynamicSessionEvent", status: ImplementationStatus::Full, note: "支持 snapshot 初始投递、按 afterSeq 的持久化事件回放以及基于 WorkspaceAgentRuntime 实时事件的 session.event 转发" },
    EventSpec { name: "onDynamicSessionLifecycle", status: ImplementationStatus::Full, note: "在 create/ensureReady/stop/restart/故障时按工作区过滤推送 SessionLifecycleSnapshot" },
    EventSpec { name: "onDynamicSessionRuntimePreferencesRequest", status: ImplementationStatus::Approximate, note: "可订阅/补投/响应 pending 请求；原生 host 无外部 CLI 发起方，可由公开注入 API 产生待响应请求" },
    EventSpec { name: "onDynamicSessionsIndexFrame", status: ImplementationStatus::Full, note: "会话索引快照与增量的 wire frame 投递（初始快照 + 实时 delta）" },
    EventSpec { name: "onDynamicStorageStartupState", status: ImplementationStatus::Full, note: "prepareStorage 时推送并支持订阅时补投当前 {generation, state}" },
    EventSpec { name: "onDynamicToolExecResource", status: ImplementationStatus::Approximate, note: "可订阅/取消；原生 host 无工具执行资源采样器，不产生事件" },
    EventSpec { name: "onDynamicWorkspaceConfigFrame", status: ImplementationStatus::Full, note: "工作区配置快照与增量的 wire frame 投递" },
    EventSpec { name: "onDynamicWorkspaceProviderRuntimeHeadersCancelled", status: ImplementationStatus::Approximate, note: "可订阅/按工作区过滤；取消事件仅由公开注入 API 产生" },
    EventSpec { name: "onDynamicWorkspaceProviderRuntimeHeadersRequest", status: ImplementationStatus::Approximate, note: "可订阅/按工作区过滤/补投 pending 请求；原生 host 无外部 CLI 发起方，可由公开注入 API 产生待响应请求" },
];

/// Returns the specs of every method that is not at the given status.
pub fn methods_with_status(status: ImplementationStatus) -> Vec<MethodSpec> {
    METHOD_SPECS
        .iter()
        .copied()
        .filter(|spec| spec.status == status)
        .collect()
}

/// Returns the specs of every event that is not at the given status.
pub fn events_with_status(status: ImplementationStatus) -> Vec<EventSpec> {
    EVENT_SPECS
        .iter()
        .copied()
        .filter(|spec| spec.status == status)
        .collect()
}

/// Counts `(full, approximate, unsupported)` methods.
pub fn method_status_counts() -> (usize, usize, usize) {
    let count = |status| METHOD_SPECS.iter().filter(|s| s.status == status).count();
    (
        count(ImplementationStatus::Full),
        count(ImplementationStatus::Approximate),
        count(ImplementationStatus::Unsupported),
    )
}

/// Counts `(full, approximate, unsupported)` events.
pub fn event_status_counts() -> (usize, usize, usize) {
    let count = |status| EVENT_SPECS.iter().filter(|s| s.status == status).count();
    (
        count(ImplementationStatus::Full),
        count(ImplementationStatus::Approximate),
        count(ImplementationStatus::Unsupported),
    )
}

/// Names of methods handled by the dispatcher (all 144 contract methods).
pub fn implemented_method_names() -> Vec<&'static str> {
    METHOD_SPECS.iter().map(|spec| spec.name).collect()
}

/// Names of events handled by `listen` (all 27 contract events).
pub fn implemented_event_names() -> Vec<&'static str> {
    EVENT_SPECS.iter().map(|spec| spec.name).collect()
}

/// Self-check: every contract method appears exactly once in [`METHOD_SPECS`]
/// and every contract event appears exactly once in [`EVENT_SPECS`].
pub fn contract_self_check() -> Result<(), String> {
    use std::collections::BTreeSet;
    let contract_methods: BTreeSet<&str> = WITCODE_AGENT_METHODS.into_iter().collect();
    let spec_methods: BTreeSet<&str> = METHOD_SPECS.iter().map(|s| s.name).collect();
    if contract_methods.len() != WITCODE_AGENT_METHODS.len() {
        return Err("duplicate method name in WITCODE_AGENT_METHODS".to_string());
    }
    if spec_methods != contract_methods {
        let missing: Vec<_> = contract_methods
            .difference(&spec_methods)
            .copied()
            .collect();
        let extra: Vec<_> = spec_methods
            .difference(&contract_methods)
            .copied()
            .collect();
        return Err(format!(
            "method inventory mismatch: missing={missing:?} extra={extra:?}"
        ));
    }
    let contract_events: BTreeSet<&str> = WITCODE_AGENT_EVENTS.into_iter().collect();
    let spec_events: BTreeSet<&str> = EVENT_SPECS.iter().map(|s| s.name).collect();
    if contract_events.len() != WITCODE_AGENT_EVENTS.len() {
        return Err("duplicate event name in WITCODE_AGENT_EVENTS".to_string());
    }
    if spec_events != contract_events {
        let missing: Vec<_> = contract_events.difference(&spec_events).copied().collect();
        let extra: Vec<_> = spec_events.difference(&contract_events).copied().collect();
        return Err(format!(
            "event inventory mismatch: missing={missing:?} extra={extra:?}"
        ));
    }
    Ok(())
}
