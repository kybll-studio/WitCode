/**
 * 账号登录可见性开关（第一阶段产品决策）。
 *
 * 为什么本产品第一阶段不需要账号登录：
 * - WitCode 当前只提供本地对话/工作区能力，模型可以通过 Provider（API Key 等）直接配置，
 *   不需要先绑定 WitCode 账号；首次启动强拉登录页会把“打开就能用”打断成“先注册再使用”。
 * - 个性化配置（OccupationOnboarding）本身不依赖 userId，匿名引导记录也能判定是否展示，
 *   因此在没有登录页的情况下仍能正常进入引导。
 *
 * 如何恢复：
 * - 把 `ACCOUNT_LOGIN_HIDDEN` 改回 `false` 即可。所有入口（启动 provider 门禁、设置页、
 *   侧栏账户菜单、命令中心登录命令）都会自动恢复，host 侧登录/OAuth 接口保持原样，
 *   本轮只是隐藏入口，没有删除任何账号能力。
 */
export const ACCOUNT_LOGIN_HIDDEN = true;

/**
 * provider 启动门禁是否应该打开登录入口。
 *
 * 隐藏账号登录期间永远不打开；恢复后沿用原语义：
 * 没有 provider family domain，或未登录且没有任何可用 provider 时引导登录。
 */
export function shouldOpenProviderLoginEntry(params: {
  hidden: boolean;
  hasProviderFamilyDomain: boolean;
  hasUser: boolean;
  hasUsableProvider: boolean;
}): boolean {
  if (params.hidden) {
    return false;
  }
  return !params.hasProviderFamilyDomain || (!params.hasUser && !params.hasUsableProvider);
}

/**
 * 设置页 / 侧栏账户菜单是否展示“登录”入口。
 * 已登录时原逻辑也不展示登录（只展示退出），这里保留同样的约束。
 */
export function shouldExposeLoginEntry(params: { hidden: boolean; hasUser: boolean }): boolean {
  return !params.hidden && !params.hasUser;
}

/**
 * 未登录时侧栏头像旁应显示的 i18n key。
 *
 * 隐藏登录期间未登录是本地使用状态，不应继续显示“连接使用/Connect”这类引导登录的文案；
 * 恢复登录入口后回到原标签。已登录时该 key 不参与展示，由调用方直接显示用户名。
 */
export function getLoggedOutProfileBadgeMessageId(params: {
  hidden: boolean;
}): "sidebar.profile.localMode" | "sidebar.profile.notLoggedIn" {
  return params.hidden ? "sidebar.profile.localMode" : "sidebar.profile.notLoggedIn";
}

/**
 * 是否启用 provider 可用性登录入口守卫（启动门禁）。
 * Web 远控根与隐藏模式都不启用：前者由桌面 host 负责 provider，后者不需要账号。
 */
export function shouldEnableProviderLoginGuard(params: {
  hidden: boolean;
  isWebRemoteControlRoot: boolean;
}): boolean {
  return !params.hidden && !params.isWebRemoteControlRoot;
}

/**
 * 隐藏登录模式下，启动完成后是否应自动准备一个 app 管理的对话工作区。
 *
 * 这样启动不再停在 WelcomeScreen，而是直接进入工作区，并把 OccupationOnboarding 挂载起来。
 * 只在启动恢复（tab 恢复 / provider 迁移 / OAuth 恢复）确实完成、没有可恢复 workspace、
 * 没有处于设置页、且不是 Web 远控根时执行；恢复出的项目/远程 workspace 会体现在
 * workspaceShellPath 上，因此不会与“恢复上次项目/远程 workspace”抢首屏。
 *
 * 注意不能再用“远程会话列表非空”阻塞：remoteWorkspaceSessions 只是持久化历史投影，
 * conversation-purpose 远程项和 allowRemoteWorkspaceRestore=false 时并不会恢复成 tab。
 * 此时 workspaceShellPath 仍为空，必须继续自动准备，否则窗口会因无 workspace 永久白屏。
 * 真正恢复成功的远程 workspace 会让 workspaceShellPath 非空，已由该条件覆盖。
 */
export function shouldAutoPrepareConversationWorkspace(params: {
  hidden: boolean;
  workspaceShellPath: string | null | undefined;
  isSettingsTabActive: boolean;
  allowOpenWorkspace: boolean;
  isWebRemoteControlRoot: boolean;
  startupReady: boolean;
}): boolean {
  if (!params.hidden) {
    return false;
  }
  if (!params.allowOpenWorkspace || params.isWebRemoteControlRoot) {
    return false;
  }
  if (params.workspaceShellPath || params.isSettingsTabActive) {
    return false;
  }
  return params.startupReady;
}

/**
 * 自动准备 workspace 的尝试次数是否还没到上限。
 *
 * 失败（如 prepareSession 期间 provider/宿主暂不可用）不能把启动永久锁死：
 * 允许有限次重试，达到上限后由调用方落到设置页并展示错误。
 */
export function shouldAttemptAutoPrepareConversationWorkspace(params: {
  attemptCount: number;
  maxAttempts: number;
}): boolean {
  return params.attemptCount < Math.max(params.maxAttempts, 1);
}

/**
 * 隐藏登录模式下，账号会话过期时是否应弹出“重新登录”对话框并进入登录入口。
 *
 * 隐藏阶段账号入口整体不可用，弹框确认后写入的 session-expired 会被吞掉，
 * 用户只会得到一个无法完成的死胡同。凭据清理仍由 OAuth 服务完成，这里只决定是否提示。
 */
export function shouldRequestOAuthReauthenticationPrompt(params: { hidden: boolean }): boolean {
  return !params.hidden;
}
