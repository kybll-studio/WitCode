import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { buildRewardsUrl, resolveRewardsOrigin, WITCODE_ENV } from "@witcode/shared";
import { usePlatform } from "@/hooks/usePlatform.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { useWitCodeStore } from "@/store/StoreProvider.js";
import { resolveTheme } from "@/useTheme.js";
import { RewardsWebview } from "@/rewards/RewardsWebview.js";
import { ACCOUNT_LOGIN_HIDDEN } from "@/lib/accountLoginVisibility.js";
import { toast } from "@/components/ui/toast.js";
import { logger } from "@/logger.js";

const RewardsContext = createContext<(() => Promise<void>) | null>(null);

/**
 * 奖励中心点击意图。
 *
 * 隐藏账号登录期间未登录用户没有可用的登录入口，不能再写入 pending login 后静默等待；
 * 改为本地提示。已登录（历史账号）仍可正常打开。
 */
export function resolveRewardsOpenIntent(params: {
  accountLoginHidden: boolean;
  hasUser: boolean;
}): "open" | "login" | "local-only" {
  if (params.hasUser) return "open";
  return params.accountLoginHidden ? "local-only" : "login";
}
export const useOpenRewards = () => useContext(RewardsContext);
export function RewardsProvider({
  children,
  desktop,
}: {
  children: ReactNode;
  desktop: boolean;
}) {
  const [opened, setOpened] = useState(false);
  const platform = usePlatform();
  const { intl, locale } = useWitCodeIntl();
  const theme = useWitCodeStore((s) => s.theme);
  const user = useWitCodeStore((s) => s.user);
  const loginAttempt = useWitCodeStore((s) => s.loginEntryAttempt);
  const requestLogin = useWitCodeStore((s) => s.requestLoginEntry);
  // 登录后营销实例会重建；续接意图由窗口级 Provider 持有，不能挂在旧 controller 上。
  const pendingLogin = useRef<number | null>(null);
  const openPage = useCallback(async () => {
    if (desktop) setOpened(true);
    else
      await platform.openExternal(
        buildRewardsUrl(
          resolveRewardsOrigin({ env: WITCODE_ENV }),
          locale,
          resolveTheme(theme) === "dark" ? "zai-dark" : "zai-light",
        ),
      );
  }, [desktop, platform, locale, theme]);
  const open = useCallback(async () => {
    const intent = resolveRewardsOpenIntent({
      accountLoginHidden: ACCOUNT_LOGIN_HIDDEN,
      hasUser: Boolean(user),
    });
    if (intent === "local-only") {
      pendingLogin.current = null;
      toast(intl.formatMessage({ id: "rewards.localOnlyNotice" }));
      return;
    }
    if (intent === "login") {
      if (pendingLogin.current === null)
        pendingLogin.current = requestLogin(undefined, "app-login");
      return;
    }
    pendingLogin.current = null;
    await openPage();
  }, [user, requestLogin, openPage, intl]);
  useEffect(() => {
    const pending = pendingLogin.current;
    if (pending === null || !loginAttempt) return;
    if (
      loginAttempt.id !== pending ||
      loginAttempt.status === "cancelled" ||
      loginAttempt.status === "failed"
    ) {
      pendingLogin.current = null;
      return;
    }
    if (loginAttempt.status === "succeeded" && user) {
      pendingLogin.current = null;
      void openPage().catch((error) => logger.warn("[rewards] 登录后打开失败", { error }));
    }
  }, [loginAttempt, user, openPage]);
  return (
    <RewardsContext.Provider value={open}>
      {children}
      {opened && <RewardsWebview onClose={() => setOpened(false)} />}
    </RewardsContext.Provider>
  );
}
