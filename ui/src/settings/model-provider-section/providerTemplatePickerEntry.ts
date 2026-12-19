import {
  BIGMODEL_PROVIDER_ID,
  BUILTIN_MODEL_PROVIDER_IDS,
  resolveModelProviderFamilyIdByProviderId,
  ZAI_PROVIDER_ID,
  type BuiltinModelProviderId,
  type OAuthProviderId,
  type ProviderFamilyDomain,
} from "@witcode/shared";

/**
 * 模型供应商设置的两个入口判定放在独立模块里，避免单测 import 整块设置页。
 * 两者都只依赖显式参数，不读取全局状态。
 */

function resolveBuiltinPresetOAuthProvider(
  presetId: BuiltinModelProviderId,
): OAuthProviderId | null {
  if (
    presetId === BUILTIN_MODEL_PROVIDER_IDS.zaiIndividualCodingPlan ||
    presetId === BUILTIN_MODEL_PROVIDER_IDS.zaiTeamCodingPlan ||
    presetId === BUILTIN_MODEL_PROVIDER_IDS.zaiStartPlan
  ) {
    return ZAI_PROVIDER_ID;
  }
  if (
    presetId === BUILTIN_MODEL_PROVIDER_IDS.bigmodelIndividualCodingPlan ||
    presetId === BUILTIN_MODEL_PROVIDER_IDS.bigmodelTeamCodingPlan ||
    presetId === BUILTIN_MODEL_PROVIDER_IDS.bigmodelStartPlan
  ) {
    return BIGMODEL_PROVIDER_ID;
  }
  return null;
}

/**
 * 预设供应商入口是否可见。
 *
 * 登录信号必须使用登录渠道（`OAuthAccountAvailability.loginProvider`），
 * 不能用 `providerFamilyDomain` 判断：国内登录未关联时它仍然可能为空。
 * 未登录时预设入口没有意义，直接隐藏；已登录时沿用按 active family 过滤的逻辑。
 */
export function shouldShowPresetProviderForActiveOAuth(
  presetId: BuiltinModelProviderId,
  providerFamilyDomain: ProviderFamilyDomain | null | undefined,
  signedIn: boolean,
  availableFamilies: readonly ProviderFamilyDomain[] = [],
): boolean {
  if (!signedIn) {
    return false;
  }
  const presetOAuthProvider = resolveBuiltinPresetOAuthProvider(presetId);
  if (!providerFamilyDomain || !presetOAuthProvider) {
    return true;
  }
  const family = resolveModelProviderFamilyIdByProviderId(presetId);
  return family === providerFamilyDomain || (family !== null && availableFamilies.includes(family));
}

/**
 * 进入模型设置时是否直接打开「添加供应商」模板选择界面。
 *
 * 只在新设备（未登录且没有任何自定义供应商）的首次判定时返回 true；
 * 显式目标（深链指定供应商）优先，选择器已打开或设置暂不可用时也不再抢占用户操作。
 */
export function shouldAutoOpenProviderTemplatePicker({
  accountAvailabilityLoaded,
  signedIn,
  customProviderCount,
  templatePickerOpen,
  hasExplicitProviderTarget,
  navigationUnavailable,
}: {
  accountAvailabilityLoaded: boolean;
  signedIn: boolean;
  customProviderCount: number;
  templatePickerOpen: boolean;
  hasExplicitProviderTarget: boolean;
  navigationUnavailable: boolean;
}): boolean {
  return (
    accountAvailabilityLoaded &&
    !signedIn &&
    customProviderCount === 0 &&
    !templatePickerOpen &&
    !hasExplicitProviderTarget &&
    !navigationUnavailable
  );
}