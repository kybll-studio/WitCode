import type { WorkspacePurpose, WitCodeTaskMeta } from "@witcode/shared";

export type WitCodeTaskListKind = "pinned" | "archived" | "timeline" | "active";
export type WitCodeTaskListSortBy = "created" | "updated";

export interface WitCodeTaskListWorkspaceScope {
  workspacePath: string;
  workspaceIdentity?: string;
  workspacePurpose?: WorkspacePurpose;
}

export interface WitCodeTaskListQuery {
  kind: WitCodeTaskListKind | "all";
  /** host 由存储 owner 确定全部范围，不接受 UI 已打开工作区作为历史目录。 */
  workspaceScopes: WitCodeTaskListWorkspaceScope[] | "host";
  sortBy: WitCodeTaskListSortBy;
  search?: string;
  limit?: number;
  /** 只返回这些会话（例如分享管理按来源会话 ID 解析跳转目标）；空数组返回空结果。 */
  taskIds?: readonly string[];
}

export type WitCodeTaskListItem = WitCodeTaskMeta & {
  searchSnippet?: string;
  searchSnippets?: string[];
};

export interface WitCodeTaskListResult {
  items: WitCodeTaskListItem[];
  total: number;
  hasMore: boolean;
}

export interface WitCodeWorkspaceEventSubscriptionParams {
  workspacePath: string;
  workspaceIdentity?: string;
}
