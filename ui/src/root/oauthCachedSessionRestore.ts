import type { OAuthCachedSessionRestoreResult, UserInfo } from "@witcode/shared";
import { shouldRequestOAuthReauthenticationPrompt } from "@/lib/accountLoginVisibility.js";
import { logger } from "@/logger.js";
import type { AlertDialogRequest } from "@/store/alertDialogStore.js";

/**
 * 启动过期和运行时撤销使用同一登录恢复入口，不重启进程或保留头像展示。
 *
 * 隐藏账号登录期间仍要清掉本地展示态（凭据本身由 OAuth 服务清理），但不能弹出
 * “重新登录”对话框或进入登录入口：入口被隐藏后，用户确认也到不了可操作页面。
 */
export async function requestOAuthReauthentication(params: {
  setUser: (user: UserInfo | null) => void;
  requestAlert: (request: AlertDialogRequest) => Promise<boolean>;
  onReauthenticationRequired: () => void;
  copy: AlertDialogRequest;
  shouldReauthenticate?: () => Promise<boolean>;
  hidden?: boolean;
}): Promise<void> {
  if (params.shouldReauthenticate && !(await params.shouldReauthenticate())) return;
  params.setUser(null);
  if (!shouldRequestOAuthReauthenticationPrompt({ hidden: Boolean(params.hidden) })) {
    // 静默处理：不弹框、不进入不可用的登录入口，也不阻塞当前 UI。
    logger.warn("[Root] 隐藏账号登录模式下已清除过期会话，跳过重新登录提示");
    return;
  }
  await params.requestAlert(params.copy);
  // 提示等待期间可能已完成新登录；只消费 owner 仍处于退出状态的旧过期事件。
  if (params.shouldReauthenticate && !(await params.shouldReauthenticate())) return;
  params.onReauthenticationRequired();
}

export async function applyCachedOAuthSessionRestoreResult(params: {
  result: OAuthCachedSessionRestoreResult;
  setUser: (user: UserInfo | null) => void;
  requestAlert: (request: AlertDialogRequest) => Promise<boolean>;
  onReauthenticationRequired: () => void;
  copy: AlertDialogRequest;
  shouldReauthenticate?: () => Promise<boolean>;
  hidden?: boolean;
}): Promise<boolean> {
  if (params.result.status === "authenticated") {
    params.setUser(params.result.userInfo);
    return true;
  }

  if (params.result.status === "reauthentication-required") {
    // 认证事实已经失效，不能等用户确认弹窗后才清 UI 登录态。
    await requestOAuthReauthentication(params);
  }

  return false;
}
