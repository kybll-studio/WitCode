// 平台能力面收敛：设置页「插件管理」的薄服务接口。
//
// 背景：pluginManagementStore / usePluginUninstall 过去直接注入 IWitCodeAgentService，
// UI 层因此散布 13 个 plugins/* 旧协议词的消费点。收敛为独立薄 service 后，UI 只依赖
// 本接口；plugins/* 词表的 host 侧消费点收拢到 pluginManagementService 一处（插件的
// 事实源在 witcode-cli 进程，服务实现仍经 agent 协议往返——plugins 词表的收口归属
// 插件能力面自身的协议演进，不在会话 v4 词表范围内）。
// 注意与既有 IPluginsService（已 retired 的 marketplace pluginStore 通道）区分：
// 那套接口按 pluginName+marketplace 寻址且方法语义过时，不复用避免签名冲突。
import type { Event } from "@witcode/rpc";
import type {
  WitCodePluginOperationProgressNotification,
  WitCodePluginsConfigureResult,
  WitCodePluginsCancelOperationResult,
  WitCodePluginsDescribeResult,
  WitCodePluginsInstallResult,
  WitCodePluginsListResult,
  WitCodePluginsMarketplaceMutationResult,
  WitCodePluginsOverviewResult,
  WitCodePluginsReferenceCatalogResult,
  WitCodePluginsRestoreBuiltinResult,
  WitCodePluginsSetEnabledResult,
  WitCodePluginsWorkspaceTrustResult,
  WitCodePluginsUninstallResult,
  WitCodePluginsValidateResult,
} from "@witcode/shared";
import { ServiceChannels } from "@witcode/shared";
import { createServiceDescriptor } from "../descriptors.js";
import type {
  WitCodeAgentAddPluginMarketplaceParams,
  WitCodeAgentConfigurePluginParams,
  WitCodeAgentCancelPluginOperationParams,
  WitCodeAgentDescribePluginParams,
  WitCodeAgentInstallPluginParams,
  WitCodeAgentPluginReferenceCatalogParams,
  WitCodeAgentResolveSuggestedPluginReferenceParams,
  WitCodeAgentResetPluginConfigParams,
  WitCodeAgentPluginViewParams,
  WitCodeAgentRemovePluginMarketplaceParams,
  WitCodeAgentRestoreBuiltinPluginParams,
  WitCodeAgentSetPluginEnabledParams,
  WitCodeAgentSetWorkspacePluginTrustParams,
  WitCodeAgentUninstallPluginParams,
  WitCodeAgentUpdatePluginMarketplaceParams,
  WitCodeAgentUpdatePluginParams,
  WitCodeAgentValidatePluginParams,
} from "../agent/agentPluginParams.js";

export interface IPluginManagementService {
  listPlugins(params: WitCodeAgentPluginViewParams): Promise<WitCodePluginsListResult>;
  /**
   * Plugin 对话引用 catalog：
   * 带 sessionId → session-owned 冻结 catalog；不带 → workspace 当前 catalog。
   * 实现路由到 workspace 级 agent client，不走插件管理独立进程。
   */
  getPluginReferenceCatalog(
    params: WitCodeAgentPluginReferenceCatalogParams,
  ): Promise<WitCodePluginsReferenceCatalogResult>;
  resolveSuggestedPluginReference(
    params: WitCodeAgentResolveSuggestedPluginReferenceParams,
  ): Promise<import("@witcode/shared").WitCodePluginsResolveSuggestedReferenceResult>;
  onDynamicPluginOperationProgress(
    operationId: string,
  ): Event<WitCodePluginOperationProgressNotification>;
  getPluginsOverview(params: WitCodeAgentPluginViewParams): Promise<WitCodePluginsOverviewResult>;
  addPluginMarketplace(
    params: WitCodeAgentAddPluginMarketplaceParams,
  ): Promise<WitCodePluginsMarketplaceMutationResult>;
  removePluginMarketplace(
    params: WitCodeAgentRemovePluginMarketplaceParams,
  ): Promise<WitCodePluginsMarketplaceMutationResult>;
  updatePluginMarketplace(
    params: WitCodeAgentUpdatePluginMarketplaceParams,
  ): Promise<WitCodePluginsMarketplaceMutationResult>;
  installPlugin(params: WitCodeAgentInstallPluginParams): Promise<WitCodePluginsInstallResult>;
  cancelPluginOperation(
    params: WitCodeAgentCancelPluginOperationParams,
  ): Promise<WitCodePluginsCancelOperationResult>;
  uninstallPlugin(params: WitCodeAgentUninstallPluginParams): Promise<WitCodePluginsUninstallResult>;
  updatePlugin(params: WitCodeAgentUpdatePluginParams): Promise<WitCodePluginsInstallResult>;
  restoreBuiltinPlugin(
    params: WitCodeAgentRestoreBuiltinPluginParams,
  ): Promise<WitCodePluginsRestoreBuiltinResult>;
  configurePlugin(params: WitCodeAgentConfigurePluginParams): Promise<WitCodePluginsConfigureResult>;
  resetPluginConfig(
    params: WitCodeAgentResetPluginConfigParams,
  ): Promise<WitCodePluginsConfigureResult>;
  validatePlugin(params: WitCodeAgentValidatePluginParams): Promise<WitCodePluginsValidateResult>;
  describePlugin(params: WitCodeAgentDescribePluginParams): Promise<WitCodePluginsDescribeResult>;
  setPluginEnabled(params: WitCodeAgentSetPluginEnabledParams): Promise<WitCodePluginsSetEnabledResult>;
  /** 信任项目目录插件：只写目标 Host 的用户域记录，对之后新建的会话生效。 */
  setWorkspacePluginTrust(
    params: WitCodeAgentSetWorkspacePluginTrustParams,
  ): Promise<WitCodePluginsWorkspaceTrustResult>;
}

export const IPluginManagementService = createServiceDescriptor<IPluginManagementService>(
  ServiceChannels.PluginManagement,
);

/** 入口只附加观测上下文；RPC 方法由 Proxy 动态提供，不能通过对象展开复制。 */
export function withPluginTelemetry(
  service: IPluginManagementService,
  telemetry: NonNullable<WitCodeAgentInstallPluginParams["telemetry"]>,
): IPluginManagementService {
  const mutations = new Set<PropertyKey>([
    "addPluginMarketplace",
    "removePluginMarketplace",
    "updatePluginMarketplace",
    "installPlugin",
    "uninstallPlugin",
    "updatePlugin",
    "restoreBuiltinPlugin",
    "configurePlugin",
    "resetPluginConfig",
    "setPluginEnabled",
  ]);
  return new Proxy(service, {
    get(target, property) {
      const method = Reflect.get(target, property, target);
      if (typeof method !== "function") return method;
      if (!mutations.has(property)) return method.bind(target);
      return (params: WitCodeAgentInstallPluginParams) =>
        method.call(target, { ...params, telemetry });
    },
  });
}
