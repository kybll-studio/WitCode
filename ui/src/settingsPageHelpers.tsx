/* oxlint-disable eslint(max-lines) -- settings helper 聚合应用常规、Agent 行为与自动归档设置。 */
import type {
  AppSettings,
  AppToolSearchMode,
  IntegratedTerminalShellOption,
  IntegratedTerminalShellSelection,
  LocalePreference,
  WitCodeInteractionBehavior,
} from "@witcode/shared";
import {
  appToolSearchModeSchema,
  DEFAULT_APP_TOOL_SEARCH_MODE,
  LOCALE_NATIVE_NAMES,
  REPLY_LANGUAGE_MAX_LENGTH,
  SUPPORTED_LOCALES,
} from "@witcode/shared";
import {
  TID_SETTINGS_ASK_USER_QUESTION_AUTO_RESOLUTION_SWITCH,
  TID_SETTINGS_NATIVE_SEARCH_SWITCH,
  TID_SETTINGS_REPLY_LANGUAGE_INPUT,
  TID_SETTINGS_TOOL_SEARCH_SELECT,
  TID_SETTINGS_TOOL_SEARCH_OPTION,
  TID_SETTINGS_TOTAL_TOKENS_REMINDER_SWITCH,
  TID_SETTINGS_AGENT_ALWAYS_BACKGROUND_SWITCH,
} from "@witcode/shared/test-ids";
import { useState, useCallback, useEffect, useRef } from "react";
import type { IPlatformService } from "@witcode/shared";
import {
  TID_SETTINGS_LOCALE_SELECT_ITEM,
  TID_SETTINGS_LOCALE_SELECT_TRIGGER,
  testId,
} from "@witcode/shared/test-ids";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select.js";
import { Switch } from "@/components/ui/switch.js";
import { Checkbox } from "@/components/ui/checkbox.js";
import { Input } from "@/components/ui/input.js";
import { Button } from "@/components/ui/button.js";
import { toast } from "@/components/ui/toast.js";
import { SettingsGroupCard, SettingsRow } from "@/settings/SettingsPageParts.js";
import { DataBaseDirControl } from "@/settings/DataBaseDirControl.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { useOptionalServices } from "@/hooks/useServices.js";
import { usePlatform } from "@/hooks/usePlatform.js";
import { isImeComposingKeyEvent } from "@/lib/imeComposition.js";
import { logger } from "@/logger.js";
import { ProactiveSuggestionsSetting } from "@/settings/ProactiveSuggestionsSetting.js";
import { PluginAutoRecommendationSetting } from "@/settings/PluginAutoRecommendationSetting.js";
import { DynamicWorkflowModeSetting } from "@/settings/DynamicWorkflowModeSetting.js";
import { normalizeInterfaceMode, type InterfaceMode } from "@/lib/interfaceMode.js";
import {
  DEFAULT_USAGE_STATUS_BAR_DISPLAY,
  DEFAULT_USAGE_STATUS_BAR_LANGUAGE,
  normalizeUsageStatusBarLanguage,
  parseUsageStatusBarContextWindow,
  toggleUsageStatusBarDisplay,
  type UsageStatusBarDisplay,
  type UsageStatusBarItemKey,
  type UsageStatusBarLanguage,
} from "@/v4/usage/usageStatusBarPreferences.js";
import {
  normalizeHttpProxyNoProxyDraft,
  readWebSearchEndpoint,
  validateHttpProxy,
  validateHttpProxyCaCertPath,
  validateHttpProxyNoProxy,
  validateWebSearchEndpoint,
} from "@/settings/settingsFieldValidation.js";
import { SearchAggregationCard } from "@/settings/search-aggregation/SearchAggregationCard.js";
import {
  DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
  WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS,
  encodeWebSearchAggregateEngines,
  normalizeWebSearchAggregateEnabled,
  normalizeWebSearchAggregateEngines,
  normalizeWebSearchAggregateEnginesDraft,
  normalizeWebSearchAggregateProxyMode,
  normalizeWebSearchAggregateProxyUrl,
  normalizeWebSearchAggregateTimeoutMs,
  resolveWebSearchAggregateEnginesForSave,
  validateWebSearchAggregateProxyUrlDraft,
  validateWebSearchAggregateTimeoutDraft,
  type WebSearchAggregateEngineId,
  type WebSearchAggregateProxyMode,
} from "@/settings/search-aggregation/searchAggregationModel.js";
import { SettingsFieldFeedback } from "@/settings/search-aggregation/SettingsFieldFeedback.js";
import {
  createSettingsPageConfig,
  resolveSettingsSectionForPlatform,
  SETTINGS_SECTION_GROUPS,
  SETTINGS_SECTIONS,
  isSettingsSectionAvailable,
  type SettingsSectionId,
} from "@/settings/settingsPageConfig.js";

export type { Locale, LocalePreference } from "@witcode/shared";
export { type SettingsSectionId };
export { createSettingsPageConfig, resolveSettingsSectionForPlatform };
export { SETTINGS_SECTION_GROUPS, SETTINGS_SECTIONS };
export { isSettingsSectionAvailable };

const TASK_AUTO_ARCHIVE_DAY_OPTIONS = [3, 7, 14, 30] as const;
const WITCODE_INTERACTION_BEHAVIOR_OPTIONS: readonly WitCodeInteractionBehavior[] = ["queue", "guide"];

/** 本机 Host 共享设置快照中由 GeneralSectionContent 持有的代理/搜索已保存值。 */
export type LocalHostGeneralSettingFields = {
  httpProxy: string;
  httpProxyNoProxy: string;
  httpProxyCaCertPath: string;
  webSearchEndpoint: string;
  webSearchAggregateEnabled: boolean;
  webSearchAggregateTimeoutMs: number;
  webSearchAggregateProxyMode: WebSearchAggregateProxyMode;
  webSearchAggregateProxyUrl: string;
  webSearchAggregateEngines: WebSearchAggregateEngineId[];
};

/**
 * 从 useSettings 订阅的本机 Host 设置快照派生代理三字段、WebSearch endpoint 与
 * 原生搜索聚合的五个设置。缺省/越界值在这里按 Host 规则归一并回显默认。
 * 外部更新（platform.onSettingsChanged 刷新 sharedSettings）会自动更新这里的已保存值；
 * GeneralSectionContent 的草稿保护会保留未保存的 dirty 草稿。
 */
export function resolveLocalHostGeneralSettingFields(
  settings: AppSettings | null | undefined,
): LocalHostGeneralSettingFields {
  return {
    httpProxy: settings?.httpProxy ?? "",
    httpProxyNoProxy: settings?.httpProxyNoProxy ?? "",
    httpProxyCaCertPath: settings?.httpProxyCaCertPath ?? "",
    webSearchEndpoint: readWebSearchEndpoint(settings),
    webSearchAggregateEnabled: normalizeWebSearchAggregateEnabled(
      settings?.webSearchAggregateEnabled,
    ),
    webSearchAggregateTimeoutMs: normalizeWebSearchAggregateTimeoutMs(
      settings?.webSearchAggregateTimeoutMs,
    ),
    webSearchAggregateProxyMode: normalizeWebSearchAggregateProxyMode(
      settings?.webSearchAggregateProxyMode,
    ),
    webSearchAggregateProxyUrl: normalizeWebSearchAggregateProxyUrl(
      settings?.webSearchAggregateProxyUrl,
    ),
    webSearchAggregateEngines: normalizeWebSearchAggregateEngines(
      settings?.webSearchAggregateEngines,
    ),
  };
}

export type SettingsLeaveConfirmationOptions = {
  title: string;
  description: string;
  confirmLabel: string;
  cancelLabel: string;
  confirmVariant: "destructive";
};

export function shouldConfirmSettingsSectionLeave(
  activeSection: SettingsSectionId,
  generalDraftDirty: boolean,
): boolean {
  return activeSection === "general" && generalDraftDirty;
}

/**
 * 通用设置页存在未保存草稿时，离开前经 useConfirmDialog 请求确认。
 * 非 general 分区或草稿干净时直接允许离开（返回 true）。
 */
export async function confirmSettingsSectionLeave({
  activeSection,
  generalDraftDirty,
  formatMessage,
  requestConfirmation,
}: {
  activeSection: SettingsSectionId;
  generalDraftDirty: boolean;
  formatMessage: (id: string) => string;
  requestConfirmation: (options: SettingsLeaveConfirmationOptions) => Promise<boolean>;
}): Promise<boolean> {
  if (!shouldConfirmSettingsSectionLeave(activeSection, generalDraftDirty)) {
    return true;
  }
  return requestConfirmation({
    title: formatMessage("settings.unsavedLeave.title"),
    description: formatMessage("settings.unsavedLeave.description"),
    confirmLabel: formatMessage("settings.unsavedLeave.confirm"),
    cancelLabel: formatMessage("settings.unsavedLeave.cancel"),
    confirmVariant: "destructive",
  });
}

/**
 * 包装设置页导航动作：草稿干净直接执行；有未保存草稿时等待确认结果，
 * 仅用户确认丢弃后才执行。
 */
export function guardSettingsSectionNavigation({
  action,
  ...params
}: {
  activeSection: SettingsSectionId;
  generalDraftDirty: boolean;
  formatMessage: (id: string) => string;
  requestConfirmation: (options: SettingsLeaveConfirmationOptions) => Promise<boolean>;
  action: () => void;
}): void {
  if (!shouldConfirmSettingsSectionLeave(params.activeSection, params.generalDraftDirty)) {
    action();
    return;
  }
  void confirmSettingsSectionLeave(params).then((confirmed) => {
    if (confirmed) action();
  });
}

/**
 * 归档偏好与归档列表集中展示，设置值和保存动作继续由 SettingsPage 持有。
 * Bugfix：关闭时禁用时长会迫使用户先开启归档，旧阈值可能立即生效；允许先保存时长再开启。
 */
export function TaskAutoArchiveSettings({
  taskAutoArchiveEnabled,
  taskAutoArchiveOlderThanDays,
  onTaskAutoArchiveEnabledChange,
  onTaskAutoArchiveOlderThanDaysChange,
}: {
  taskAutoArchiveEnabled: boolean;
  taskAutoArchiveOlderThanDays: number;
  onTaskAutoArchiveEnabledChange: (enabled: boolean) => Promise<void>;
  onTaskAutoArchiveOlderThanDaysChange: (days: number) => Promise<void>;
}) {
  const { intl } = useWitCodeIntl();
  return (
    <SettingsGroupCard>
      <SettingsRow
        searchId="settings.taskAutoArchive"
        controlLayout="wide"
        label={intl.formatMessage({ id: "settings.taskAutoArchive" })}
        description={intl.formatMessage({
          id: "settings.taskAutoArchiveDescription",
        })}
        control={
          <Switch
            data-testid="archive-auto-archive-switch"
            aria-label={intl.formatMessage({ id: "settings.taskAutoArchive" })}
            checked={taskAutoArchiveEnabled}
            onCheckedChange={(checked) => {
              void onTaskAutoArchiveEnabledChange(checked);
            }}
          />
        }
      />
      <SettingsRow
        searchId="settings.taskAutoArchiveDays"
        controlLayout="wide"
        label={intl.formatMessage({ id: "settings.taskAutoArchiveDays" })}
        description={intl.formatMessage({
          id: "settings.taskAutoArchiveDaysDescription",
        })}
        control={
          <Select
            value={String(taskAutoArchiveOlderThanDays)}
            onValueChange={(value) => {
              void onTaskAutoArchiveOlderThanDaysChange(Number(value));
            }}
          >
            <SelectTrigger
              data-testid="archive-auto-archive-days"
              aria-label={intl.formatMessage({ id: "settings.taskAutoArchiveDays" })}
              size="lg"
              className="w-full min-w-0 justify-between"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {TASK_AUTO_ARCHIVE_DAY_OPTIONS.map((days) => (
                <SelectItem key={days} value={String(days)}>
                  {intl.formatMessage({
                    id: `settings.taskAutoArchiveDays.option.${days}`,
                  })}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        }
      />
    </SettingsGroupCard>
  );
}

function settingsErrorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

const trimSettingValue = (value: string) => value.trim();
const validateNoSettingConstraint = (_value: string): string | null => null;

/**
 * 单字段文本设置的草稿/saving/校验状态。
 * 保存失败在这里统一 toast 错误；保存成功由父 handler 负责 toast/写盘，再把 savedValue
 * 传回来，此时行内展示“已保存”提示。
 */
function useSettingsDraftField({
  savedValue,
  normalize,
  validate,
  onSave,
  normalizeSavedValue,
  savedHintId: savedHintIdOption = "settings.settingsSavedHint",
}: {
  savedValue: string;
  normalize: (value: string) => string;
  validate: (value: string) => string | null;
  onSave: (value: string) => Promise<void>;
  /**
   * 可选：保存后 Host 会把值归一成另一种表示（例如空引擎列表回退默认 5 个）。
   * 成功时把草稿切到该表示，避免“宿主已保存默认值、界面草稿却仍是空串”的脏状态。
   */
  normalizeSavedValue?: (value: string) => string;
  savedHintId?: string;
}) {
  const { intl } = useWitCodeIntl();
  const [draft, setDraft] = useState(savedValue);
  const [errorId, setErrorId] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const draftRef = useRef(draft);
  const previousSavedValueRef = useRef(savedValue);
  const lastCommittedValueRef = useRef<string | null>(null);
  const normalizeRef = useRef(normalize);
  draftRef.current = draft;
  normalizeRef.current = normalize;

  useEffect(() => {
    const previousSavedValue = previousSavedValueRef.current;
    previousSavedValueRef.current = savedValue;
    const normalizedDraft = normalizeRef.current(draftRef.current);
    const committed = lastCommittedValueRef.current;
    // 自己刚保存成功的值由父级（sharedSettings 刷新）回传：规范化草稿并保留“已保存”提示。
    if (committed !== null && committed === savedValue && normalizedDraft === committed) {
      lastCommittedValueRef.current = null;
      setDraft(savedValue);
      setErrorId(null);
      setSaved(true);
      return;
    }
    // 外部设置刷新（如其他窗口修改）时，未保存的 dirty 草稿优先，不允许被覆盖。
    if (normalizedDraft !== previousSavedValue) {
      lastCommittedValueRef.current = null;
      setSaved(false);
      return;
    }
    lastCommittedValueRef.current = null;
    setDraft(savedValue);
    setErrorId(null);
    setSaved(false);
  }, [savedValue]);

  const normalized = normalize(draft);
  const dirty = normalized !== savedValue;

  const handleChange = useCallback(
    (raw: string) => {
      lastCommittedValueRef.current = null;
      setDraft(raw);
      setSaved(false);
      setErrorId((currentError) => (currentError ? validate(raw) : null));
    },
    [validate],
  );

  const handleBlur = useCallback(() => {
    setErrorId(validate(draft));
  }, [draft, validate]);

  const handleSave = useCallback(async () => {
    if (saving) return;
    const validationErrorId = validate(draft);
    setErrorId(validationErrorId);
    if (validationErrorId) return;
    setSaving(true);
    try {
      const nextValue = normalize(draft);
      await onSave(nextValue);
      const committedValue = normalizeSavedValue ? normalizeSavedValue(nextValue) : nextValue;
      lastCommittedValueRef.current = committedValue;
      setDraft(committedValue);
      setErrorId(null);
      setSaved(true);
    } catch (error) {
      logger.warn("[settings] 保存设置失败", { error: settingsErrorMessage(error) });
      toast(
        intl.formatMessage(
          { id: "settings.settingsSaveFailed" },
          { error: settingsErrorMessage(error) },
        ),
      );
    } finally {
      setSaving(false);
    }
  }, [draft, intl, normalize, normalizeSavedValue, onSave, saving, validate]);

  return {
    draft,
    dirty,
    errorId,
    saving,
    savedHintId: saved && !dirty ? savedHintIdOption : undefined,
    handleChange,
    handleBlur,
    handleSave,
  };
}

export function GeneralSectionContent({
  localePreference,
  interfaceMode = "coding",
  setInterfaceMode = () => {},
  notificationEnabled,
  notificationSoundEnabled,
  closeToTrayOnWindows,
  keepAwakeWhileRunning = false,
  mobilePushEnabled = true,
  desktopChromiumHardwareAccelerationEnabled = true,
  receivePreviewUpdates,
  autoDownloadAndInstallUpdates,
  dataBaseDir,
  terminalInheritSystemProfile = true,
  terminalFontFamily = "",
  integratedTerminalShell = { mode: "auto" },
  integratedTerminalShellOptions = [],
  httpProxy = "",
  httpProxyNoProxy = "",
  httpProxyCaCertPath = "",
  webSearchEndpoint = "",
  webSearchAggregateEnabled = true,
  webSearchAggregateTimeoutMs = WEB_SEARCH_AGGREGATE_DEFAULT_TIMEOUT_MS,
  webSearchAggregateProxyMode = "auto",
  webSearchAggregateProxyUrl = "",
  webSearchAggregateEngines = DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
  defaultHomeDir,
  isDesktop,
  isWindowsDesktop,
  isLinuxDesktop,
  desktopCloseToTray,
  showIntegratedTerminalShell = false,
  setLocalePreference,
  setNotificationEnabled,
  setNotificationSoundEnabled,
  onDataBaseDirChange,
  onSelectDataBaseDir,
  onTerminalInheritSystemProfileChange = async () => {},
  onTerminalFontFamilyChange = async () => {},
  onIntegratedTerminalShellChange = async () => {},
  onHttpProxyChange = async () => {},
  onHttpProxyNoProxyChange = async () => {},
  onHttpProxyCaCertPathChange = async () => {},
  onWebSearchEndpointChange = async () => {},
  onWebSearchAggregateEnabledChange = async () => {},
  onWebSearchAggregateTimeoutMsChange = async () => {},
  onWebSearchAggregateProxyModeChange = async () => {},
  onWebSearchAggregateProxyUrlChange = async () => {},
  onWebSearchAggregateEnginesChange = async () => {},
  onCloseToTrayOnWindowsChange,
  onKeepAwakeWhileRunningChange = async () => {},
  onAutoDownloadAndInstallUpdatesChange = async () => {},
  onOpenOnboardingDialog,
  onDraftDirtyChange,
}: {
  localePreference: LocalePreference;
  interfaceMode?: InterfaceMode;
  setInterfaceMode?: (mode: InterfaceMode) => void;
  notificationEnabled: boolean;
  notificationSoundEnabled: boolean;
  closeToTrayOnWindows: boolean;
  keepAwakeWhileRunning?: boolean;
  /** 本机 offline push 上报开关（spec：docs/web-remote-control/mobile-event-push.md 6.4），仅桌面端展示 */
  mobilePushEnabled?: boolean;
  desktopChromiumHardwareAccelerationEnabled?: boolean;
  receivePreviewUpdates: boolean;
  autoDownloadAndInstallUpdates: boolean;
  dataBaseDir: string;
  terminalInheritSystemProfile: boolean;
  terminalFontFamily: string;
  integratedTerminalShell?: IntegratedTerminalShellSelection;
  integratedTerminalShellOptions?: IntegratedTerminalShellOption[];
  httpProxy?: string;
  httpProxyNoProxy?: string;
  httpProxyCaCertPath?: string;
  /** 可选 WebSearch HTTP 接口覆盖；空串表示未配置（WebSearch fail-closed）。 */
  webSearchEndpoint?: string;
  /** 原生搜索聚合总开关（默认开启）；关闭后模型无法使用 WebSearchAggregate/SearchEngines。 */
  webSearchAggregateEnabled?: boolean;
  /** 单次聚合搜索超时（毫秒）；保存前校验 1000–60000。 */
  webSearchAggregateTimeoutMs?: number;
  /** 聚合搜索代理模式：auto/off/manual。 */
  webSearchAggregateProxyMode?: WebSearchAggregateProxyMode;
  /** manual 模式的手动代理地址；空串表示清除。 */
  webSearchAggregateProxyUrl?: string;
  /** 启用的引擎 id；空列表按默认 5 个处理。 */
  webSearchAggregateEngines?: readonly WebSearchAggregateEngineId[];
  defaultHomeDir: string;
  isDesktop?: boolean;
  isWindowsDesktop?: boolean;
  /** Linux 桌面端（isDesktop 且非 win/mac）；关闭驻留托盘设置在 Linux 上按能力自适应展示 */
  isLinuxDesktop?: boolean;
  /** 桌面关闭驻留托盘能力状态（Windows/Linux 共用；macOS 不展示该行） */
  desktopCloseToTray?: {
    /** 能力探测中或确认不可用，开关锁定 */
    disabled: boolean;
    /** 确认不可用（描述文案切换为"未提供系统托盘"） */
    unavailable: boolean;
    /** GNOME 系桌面且无托盘（追加 AppIndicator 扩展安装提示） */
    gnomeLikeHint: boolean;
  };
  showIntegratedTerminalShell?: boolean;
  platform?: IPlatformService;
  setLocalePreference: (locale: LocalePreference) => void;
  setNotificationEnabled: (enabled: boolean) => void;
  setNotificationSoundEnabled: (enabled: boolean) => void;
  onDataBaseDirChange: (dir: string) => Promise<void>;
  onSelectDataBaseDir: () => Promise<string | null>;
  onTerminalInheritSystemProfileChange: (enabled: boolean) => Promise<void>;
  onTerminalFontFamilyChange: (fontFamily: string) => Promise<void>;
  onIntegratedTerminalShellChange?: (selection: IntegratedTerminalShellSelection) => Promise<void>;
  onHttpProxyChange?: (httpProxy: string) => Promise<void>;
  onHttpProxyNoProxyChange?: (noProxy: string) => Promise<void>;
  onHttpProxyCaCertPathChange?: (caCertPath: string) => Promise<void>;
  onWebSearchEndpointChange?: (endpoint: string) => Promise<void>;
  onWebSearchAggregateEnabledChange?: (enabled: boolean) => Promise<void>;
  onWebSearchAggregateTimeoutMsChange?: (timeoutMs: number) => Promise<void>;
  onWebSearchAggregateProxyModeChange?: (
    mode: WebSearchAggregateProxyMode,
  ) => Promise<void>;
  onWebSearchAggregateProxyUrlChange?: (proxyUrl: string) => Promise<void>;
  onWebSearchAggregateEnginesChange?: (
    engines: WebSearchAggregateEngineId[],
  ) => Promise<void>;
  onCloseToTrayOnWindowsChange: (enabled: boolean) => Promise<void>;
  onKeepAwakeWhileRunningChange?: (enabled: boolean) => Promise<void>;
  onAutoDownloadAndInstallUpdatesChange: (enabled: boolean) => Promise<void>;
  onOpenOnboardingDialog: () => void;
  /** 草稿脏状态变化（用于页面级离开确认与 beforeunload）。 */
  onDraftDirtyChange?: (dirty: boolean) => void;
}) {
  const { intl } = useWitCodeIntl();
  const hasServices = Boolean(useOptionalServices());
  // 终端字体与代理/WebSearch 字段共享草稿/校验/保存状态（含字段级错误与保存中锁定）。
  const terminalFontFamilyField = useSettingsDraftField({
    savedValue: terminalFontFamily,
    normalize: trimSettingValue,
    validate: validateNoSettingConstraint,
    onSave: onTerminalFontFamilyChange,
  });
  const integratedTerminalShellValue =
    integratedTerminalShell.mode === "shell" ? integratedTerminalShell.id : "auto";
  const selectedIntegratedTerminalShellOption =
    integratedTerminalShell.mode === "shell"
      ? (integratedTerminalShellOptions.find(
          (option) => option.id === integratedTerminalShell.id,
        ) ?? {
          dialect: integratedTerminalShell.dialect,
          id: integratedTerminalShell.id,
          label: integratedTerminalShell.label,
          path: integratedTerminalShell.path,
          source: "system" as const,
        })
      : undefined;
  const visibleIntegratedTerminalShellOptions = selectedIntegratedTerminalShellOption
    ? [
        selectedIntegratedTerminalShellOption,
        ...integratedTerminalShellOptions.filter(
          (option) => option.id !== selectedIntegratedTerminalShellOption.id,
        ),
      ]
    : integratedTerminalShellOptions;

  const handleIntegratedTerminalShellChange = useCallback(
    async (value: string) => {
      if (value === "auto") {
        await onIntegratedTerminalShellChange({ mode: "auto" });
        return;
      }
      const option = visibleIntegratedTerminalShellOptions.find(
        (candidate) => candidate.id === value,
      );
      if (!option) {
        return;
      }
      await onIntegratedTerminalShellChange({
        mode: "shell",
        dialect: option.dialect,
        id: option.id,
        label: option.label,
        path: option.path,
      });
    },
    [onIntegratedTerminalShellChange, visibleIntegratedTerminalShellOptions],
  );

  const httpProxyField = useSettingsDraftField({
    savedValue: httpProxy,
    normalize: trimSettingValue,
    validate: validateHttpProxy,
    onSave: onHttpProxyChange,
    savedHintId: "settings.settingsSavedRestartHint",
  });

  const httpProxyNoProxyField = useSettingsDraftField({
    savedValue: httpProxyNoProxy,
    normalize: normalizeHttpProxyNoProxyDraft,
    validate: validateHttpProxyNoProxy,
    onSave: onHttpProxyNoProxyChange,
    savedHintId: "settings.settingsSavedRestartHint",
  });

  const httpProxyCaCertPathField = useSettingsDraftField({
    savedValue: httpProxyCaCertPath,
    normalize: trimSettingValue,
    validate: validateHttpProxyCaCertPath,
    onSave: onHttpProxyCaCertPathChange,
    savedHintId: "settings.settingsSavedRestartHint",
  });

  const webSearchEndpointField = useSettingsDraftField({
    savedValue: webSearchEndpoint,
    normalize: trimSettingValue,
    validate: validateWebSearchEndpoint,
    onSave: onWebSearchEndpointChange,
    savedHintId: "settings.settingsSavedHint",
  });

  // 搜索聚合：超时 / 手动代理 / 引擎多选沿用同一草稿/校验/保存状态机；
  // 开关与代理模式是枚举/布尔，和现有设置一样即时写盘。
  const aggregateTimeoutField = useSettingsDraftField({
    savedValue: String(webSearchAggregateTimeoutMs),
    normalize: trimSettingValue,
    validate: validateWebSearchAggregateTimeoutDraft,
    onSave: (value) => onWebSearchAggregateTimeoutMsChange(Number(value)),
    savedHintId: "settings.webSearchAggregateSaved",
  });

  const aggregateProxyUrlField = useSettingsDraftField({
    savedValue: webSearchAggregateProxyUrl,
    normalize: trimSettingValue,
    validate: validateWebSearchAggregateProxyUrlDraft,
    onSave: onWebSearchAggregateProxyUrlChange,
    savedHintId: "settings.webSearchAggregateSaved",
  });

  const aggregateEnginesField = useSettingsDraftField({
    savedValue: encodeWebSearchAggregateEngines(webSearchAggregateEngines),
    normalize: normalizeWebSearchAggregateEnginesDraft,
    validate: () => null,
    onSave: (value) =>
      onWebSearchAggregateEnginesChange(resolveWebSearchAggregateEnginesForSave(value)),
    // 空选择保存后 Host 会落成默认 5 个引擎；草稿同步到该表示，避免保存后仍显示为空。
    normalizeSavedValue: (value) =>
      encodeWebSearchAggregateEngines(resolveWebSearchAggregateEnginesForSave(value)),
    savedHintId: "settings.webSearchAggregateSaved",
  });

  const anyDraftDirty =
    terminalFontFamilyField.dirty ||
    httpProxyField.dirty ||
    httpProxyNoProxyField.dirty ||
    httpProxyCaCertPathField.dirty ||
    webSearchEndpointField.dirty ||
    aggregateTimeoutField.dirty ||
    aggregateProxyUrlField.dirty ||
    aggregateEnginesField.dirty;

  useEffect(() => {
    onDraftDirtyChange?.(anyDraftDirty);
  }, [anyDraftDirty, onDraftDirtyChange]);

  useEffect(
    () => () => {
      onDraftDirtyChange?.(false);
    },
    [onDraftDirtyChange],
  );

  return (
    <div className="space-y-4">
      {anyDraftDirty ? (
        <div
          role="status"
          data-testid="settings-general-unsaved-indicator"
          className="rounded-lg border border-warning/40 bg-warning/10 px-3 py-2 text-ui-sm text-warning"
        >
          {intl.formatMessage({ id: "settings.personalization.unsaved" })}
        </div>
      ) : null}
      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.locale"
          label={intl.formatMessage({ id: "settings.locale" })}
          description={intl.formatMessage({ id: "settings.localeDescription" })}
          control={
            <Select
              value={localePreference}
              onValueChange={(value) => setLocalePreference(value as LocalePreference)}
            >
              <SelectTrigger
                size="lg"
                className="w-[260px] min-w-0 justify-between"
                data-testid={TID_SETTINGS_LOCALE_SELECT_TRIGGER}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem
                  value="system"
                  data-testid={testId(TID_SETTINGS_LOCALE_SELECT_ITEM, "system")}
                >
                  {intl.formatMessage({ id: "settings.locale.system" })}
                </SelectItem>
                {/* 语言选项显示各语言本名（LOCALE_NATIVE_NAMES），不随界面语言翻译。 */}
                {SUPPORTED_LOCALES.map((locale) => (
                  <SelectItem
                    key={locale}
                    value={locale}
                    lang={locale}
                    data-testid={testId(TID_SETTINGS_LOCALE_SELECT_ITEM, locale)}
                  >
                    {LOCALE_NATIVE_NAMES[locale]}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          }
        />
      </SettingsGroupCard>

      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.interfaceMode"
          controlLayout="wide"
          label={intl.formatMessage({ id: "settings.interfaceMode" })}
          description={intl.formatMessage({ id: "settings.interfaceMode.description" })}
          control={
            <Select
              value={interfaceMode}
              onValueChange={(value) => setInterfaceMode(normalizeInterfaceMode(value))}
            >
              <SelectTrigger
                size="lg"
                className="w-full min-w-0 sm:w-64"
                aria-label={intl.formatMessage({ id: "settings.interfaceMode" })}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="coding">
                  {intl.formatMessage({ id: "settings.interfaceMode.coding" })}
                </SelectItem>
                <SelectItem value="office">
                  {intl.formatMessage({ id: "settings.interfaceMode.office" })}
                </SelectItem>
              </SelectContent>
            </Select>
          }
        />
        {hasServices ? <ProactiveSuggestionsSetting /> : null}
      </SettingsGroupCard>

      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.terminalProfile"
          label={intl.formatMessage({ id: "settings.terminalProfile" })}
          description={intl.formatMessage({ id: "settings.terminalProfileDescription" })}
          control={
            <Switch
              checked={terminalInheritSystemProfile}
              onCheckedChange={(checked) => {
                void onTerminalInheritSystemProfileChange(checked);
              }}
            />
          }
        />
        <SettingsRow
          searchId="settings.terminalFontFamily"
          label={intl.formatMessage({ id: "settings.terminalFontFamily" })}
          description={intl.formatMessage({ id: "settings.terminalFontFamilyDescription" })}
          control={
            <Button
              type="button"
              size="lg"
              disabled={!terminalFontFamilyField.dirty || terminalFontFamilyField.saving}
              onClick={() => void terminalFontFamilyField.handleSave()}
            >
              {intl.formatMessage({ id: "settings.dataBaseDirSave" })}
            </Button>
          }
          detail={
            <>
              <Input
                size="lg"
                value={terminalFontFamilyField.draft}
                placeholder={intl.formatMessage({
                  id: "settings.terminalFontFamilyPlaceholder",
                })}
                onChange={(event) => {
                  terminalFontFamilyField.handleChange(event.currentTarget.value);
                }}
                onBlur={terminalFontFamilyField.handleBlur}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    terminalFontFamilyField.dirty &&
                    !terminalFontFamilyField.saving
                  ) {
                    void terminalFontFamilyField.handleSave();
                  }
                }}
                className="max-w-[520px] font-mono"
              />
              <SettingsFieldFeedback
                errorId={terminalFontFamilyField.errorId}
                savedHintId={terminalFontFamilyField.savedHintId}
              />
            </>
          }
        />
        {showIntegratedTerminalShell ? (
          <SettingsRow
            searchId="settings.integratedTerminalShell"
            label={intl.formatMessage({ id: "settings.integratedTerminalShell" })}
            description={intl.formatMessage({
              id: "settings.integratedTerminalShellDescription",
            })}
            control={
              <Select
                value={integratedTerminalShellValue}
                onValueChange={(value) => {
                  void handleIntegratedTerminalShellChange(value);
                }}
              >
                <SelectTrigger size="lg" className="w-[260px] min-w-0 justify-between">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="auto">
                    {intl.formatMessage({ id: "settings.integratedTerminalShell.auto" })}
                  </SelectItem>
                  {visibleIntegratedTerminalShellOptions.map((option) => (
                    <SelectItem key={option.id} value={option.id}>
                      {option.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            }
          />
        ) : null}
      </SettingsGroupCard>

      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.httpProxy"
          label={intl.formatMessage({ id: "settings.httpProxy" })}
          description={intl.formatMessage({ id: "settings.httpProxyDescription" })}
          control={
            <Button
              type="button"
              size="lg"
              data-testid="settings-http-proxy-save"
              disabled={!httpProxyField.dirty || httpProxyField.saving}
              onClick={() => void httpProxyField.handleSave()}
            >
              {intl.formatMessage({ id: "settings.dataBaseDirSave" })}
            </Button>
          }
          detail={
            <>
              <Input
                size="lg"
                value={httpProxyField.draft}
                data-testid="settings-http-proxy-input"
                aria-invalid={Boolean(httpProxyField.errorId)}
                placeholder={intl.formatMessage({
                  id: "settings.httpProxyPlaceholder",
                })}
                onChange={(event) => {
                  httpProxyField.handleChange(event.currentTarget.value);
                }}
                onBlur={httpProxyField.handleBlur}
                onKeyDown={(event) => {
                  if (event.key === "Enter" && httpProxyField.dirty && !httpProxyField.saving) {
                    void httpProxyField.handleSave();
                  }
                }}
                className="max-w-[520px] font-mono"
              />
              <SettingsFieldFeedback
                errorId={httpProxyField.errorId}
                savedHintId={httpProxyField.savedHintId}
              />
            </>
          }
        />
        {/* No Proxy 与 HTTP 代理共同决定同一出口策略，必须贴在代理地址下面。*/}
        <SettingsRow
          searchId="settings.httpProxyNoProxy"
          label={intl.formatMessage({ id: "settings.httpProxyNoProxy" })}
          description={intl.formatMessage({
            id: "settings.httpProxyNoProxyDescription",
          })}
          control={
            <Button
              type="button"
              size="lg"
              data-testid="settings-http-proxy-no-proxy-save"
              disabled={!httpProxyNoProxyField.dirty || httpProxyNoProxyField.saving}
              onClick={() => void httpProxyNoProxyField.handleSave()}
            >
              {intl.formatMessage({ id: "settings.dataBaseDirSave" })}
            </Button>
          }
          detail={
            <>
              <Input
                size="lg"
                value={httpProxyNoProxyField.draft}
                data-testid="settings-http-proxy-no-proxy-input"
                aria-invalid={Boolean(httpProxyNoProxyField.errorId)}
                placeholder={intl.formatMessage({
                  id: "settings.httpProxyNoProxyPlaceholder",
                })}
                onChange={(event) => {
                  httpProxyNoProxyField.handleChange(event.currentTarget.value);
                }}
                onBlur={httpProxyNoProxyField.handleBlur}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    httpProxyNoProxyField.dirty &&
                    !httpProxyNoProxyField.saving
                  ) {
                    void httpProxyNoProxyField.handleSave();
                  }
                }}
                className="max-w-[520px] font-mono"
              />
              <SettingsFieldFeedback
                errorId={httpProxyNoProxyField.errorId}
                savedHintId={httpProxyNoProxyField.savedHintId}
              />
            </>
          }
        />
        {/* 自定义 CA 属于 HTTP 代理的同一网络出口策略，必须跟代理输入放在同一卡片里。*/}
        <SettingsRow
          searchId="settings.httpProxyCaCertPath"
          label={intl.formatMessage({ id: "settings.httpProxyCaCertPath" })}
          description={intl.formatMessage({
            id: "settings.httpProxyCaCertPathDescription",
          })}
          control={
            <Button
              type="button"
              size="lg"
              data-testid="settings-http-proxy-ca-cert-path-save"
              disabled={!httpProxyCaCertPathField.dirty || httpProxyCaCertPathField.saving}
              onClick={() => void httpProxyCaCertPathField.handleSave()}
            >
              {intl.formatMessage({ id: "settings.dataBaseDirSave" })}
            </Button>
          }
          detail={
            <>
              <Input
                size="lg"
                value={httpProxyCaCertPathField.draft}
                data-testid="settings-http-proxy-ca-cert-path-input"
                aria-invalid={Boolean(httpProxyCaCertPathField.errorId)}
                placeholder={intl.formatMessage({
                  id: "settings.httpProxyCaCertPathPlaceholder",
                })}
                onChange={(event) => {
                  httpProxyCaCertPathField.handleChange(event.currentTarget.value);
                }}
                onBlur={httpProxyCaCertPathField.handleBlur}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    httpProxyCaCertPathField.dirty &&
                    !httpProxyCaCertPathField.saving
                  ) {
                    void httpProxyCaCertPathField.handleSave();
                  }
                }}
                className="max-w-[520px] font-mono"
              />
              <SettingsFieldFeedback
                errorId={httpProxyCaCertPathField.errorId}
                savedHintId={httpProxyCaCertPathField.savedHintId}
              />
            </>
          }
        />
      </SettingsGroupCard>

      <SearchAggregationCard
        enabled={webSearchAggregateEnabled}
        timeoutField={aggregateTimeoutField}
        proxyMode={webSearchAggregateProxyMode}
        proxyUrlField={aggregateProxyUrlField}
        enginesField={aggregateEnginesField}
        onEnabledChange={(enabled) => {
          void onWebSearchAggregateEnabledChange(enabled);
        }}
        onProxyModeChange={(mode) => {
          void onWebSearchAggregateProxyModeChange(mode);
        }}
      />

      <SettingsGroupCard>
        <SettingsRow
          label={intl.formatMessage({ id: "settings.webSearchEndpoint" })}
          description={intl.formatMessage({ id: "settings.webSearchEndpointDescription" })}
          control={
            <Button
              type="button"
              size="lg"
              data-testid="settings-web-search-endpoint-save"
              disabled={!webSearchEndpointField.dirty || webSearchEndpointField.saving}
              onClick={() => void webSearchEndpointField.handleSave()}
            >
              {intl.formatMessage({ id: "settings.dataBaseDirSave" })}
            </Button>
          }
          detail={
            <>
              <Input
                size="lg"
                value={webSearchEndpointField.draft}
                aria-invalid={Boolean(webSearchEndpointField.errorId)}
                data-testid="settings-web-search-endpoint-input"
                placeholder={intl.formatMessage({
                  id: "settings.webSearchEndpointPlaceholder",
                })}
                onChange={(event) => {
                  webSearchEndpointField.handleChange(event.currentTarget.value);
                }}
                onBlur={webSearchEndpointField.handleBlur}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    webSearchEndpointField.dirty &&
                    !webSearchEndpointField.saving
                  ) {
                    void webSearchEndpointField.handleSave();
                  }
                }}
                className="max-w-[520px] font-mono"
              />
              <SettingsFieldFeedback
                errorId={webSearchEndpointField.errorId}
                savedHintId={webSearchEndpointField.savedHintId}
              />
            </>
          }
        />
      </SettingsGroupCard>

      <SettingsGroupCard>
        {isDesktop ? (
          <>
            <SettingsRow
              searchId="settings.desktopChromiumHardwareAcceleration"
              label={intl.formatMessage({
                id: "settings.desktopChromiumHardwareAcceleration",
              })}
              description={intl.formatMessage({
                id: "settings.desktopChromiumHardwareAccelerationUnavailable",
              })}
              control={
                <Switch
                  aria-label={intl.formatMessage({
                    id: "settings.desktopChromiumHardwareAcceleration",
                  })}
                  checked={desktopChromiumHardwareAccelerationEnabled}
                  disabled
                />
              }
            />
            <SettingsRow
              searchId="settings.receivePreviewUpdates"
              label={intl.formatMessage({ id: "settings.receivePreviewUpdates" })}
              description={intl.formatMessage({
                id: "settings.receivePreviewUpdatesUnavailable",
              })}
              control={
                <Switch
                  aria-label={intl.formatMessage({ id: "settings.receivePreviewUpdates" })}
                  checked={receivePreviewUpdates}
                  disabled
                />
              }
            />
            <SettingsRow
              searchId="settings.autoDownloadAndInstallUpdates"
              label={intl.formatMessage({
                id: "settings.autoDownloadAndInstallUpdates",
              })}
              description={intl.formatMessage({
                id: "settings.autoDownloadAndInstallUpdatesDescription",
              })}
              control={
                <Switch
                  aria-label={intl.formatMessage({
                    id: "settings.autoDownloadAndInstallUpdates",
                  })}
                  checked={autoDownloadAndInstallUpdates}
                  onCheckedChange={(checked) => {
                    void onAutoDownloadAndInstallUpdatesChange(checked);
                  }}
                />
              }
            />
          </>
        ) : null}
        <SettingsRow
          searchId="settings.notification"
          label={intl.formatMessage({ id: "settings.notification" })}
          description={intl.formatMessage({
            id: "settings.notificationDescription",
          })}
          control={
            <Switch checked={notificationEnabled} onCheckedChange={setNotificationEnabled} />
          }
        />
        <SettingsRow
          searchId="settings.notificationSound"
          label={intl.formatMessage({ id: "settings.notificationSound" })}
          description={intl.formatMessage({
            id: "settings.notificationSoundDescription",
          })}
          control={
            <Switch
              checked={notificationSoundEnabled}
              disabled={!notificationEnabled}
              onCheckedChange={setNotificationSoundEnabled}
            />
          }
        />
        {isDesktop ? (
          <SettingsRow
            searchId="settings.mobilePush"
            label={intl.formatMessage({ id: "settings.mobilePush" })}
            description={intl.formatMessage({ id: "settings.mobilePushUnavailable" })}
            control={
              <Switch
                aria-label={intl.formatMessage({ id: "settings.mobilePush" })}
                data-testid="settings-mobile-push-switch"
                checked={mobilePushEnabled}
                disabled
              />
            }
          />
        ) : null}
        {isWindowsDesktop || isLinuxDesktop ? (
          <SettingsRow
            searchId="settings.closeToTrayOnWindows"
            label={intl.formatMessage({ id: "settings.closeToTrayOnWindows" })}
            description={
              desktopCloseToTray?.unavailable
                ? desktopCloseToTray.gnomeLikeHint
                  ? `${intl.formatMessage({ id: "settings.closeToTrayUnavailable" })} ${intl.formatMessage({ id: "settings.closeToTrayGnomeHint" })}`
                  : intl.formatMessage({ id: "settings.closeToTrayUnavailable" })
                : intl.formatMessage({
                    id: "settings.closeToTrayOnWindowsDescription",
                  })
            }
            control={
              <Switch
                aria-label={intl.formatMessage({ id: "settings.closeToTrayOnWindows" })}
                checked={closeToTrayOnWindows}
                // 托盘能力未知（探测中）或确认不可用时都锁定，防止误开导致关窗失联
                //（spec：docs/desktop/linux-close-to-tray.md）；Windows Tauri 构建无托盘能力时同样锁定。
                disabled={Boolean(desktopCloseToTray?.disabled)}
                onCheckedChange={(checked) => {
                  void onCloseToTrayOnWindowsChange(checked);
                }}
              />
            }
          />
        ) : null}
        {isDesktop ? (
          <SettingsRow
            searchId="settings.keepAwakeWhileRunning"
            label={intl.formatMessage({ id: "settings.keepAwakeWhileRunning" })}
            description={intl.formatMessage({
              id: isWindowsDesktop
                ? "settings.keepAwakeWhileRunningDescription"
                : "settings.keepAwakeUnsupported",
            })}
            control={
              <Switch
                aria-label={intl.formatMessage({
                  id: "settings.keepAwakeWhileRunning",
                })}
                checked={keepAwakeWhileRunning}
                disabled={!isWindowsDesktop}
                onCheckedChange={(checked) => {
                  void onKeepAwakeWhileRunningChange(checked);
                }}
              />
            }
          />
        ) : null}
      </SettingsGroupCard>

      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.dataBaseDir"
          label={intl.formatMessage({ id: "settings.dataBaseDir" })}
          description={intl.formatMessage({
            id: "settings.dataBaseDirDescription",
          })}
          control={
            <DataBaseDirControl
              dataBaseDir={dataBaseDir}
              defaultHomeDir={defaultHomeDir}
              onDataBaseDirChange={onDataBaseDirChange}
              onSelectDataBaseDir={onSelectDataBaseDir}
            />
          }
        />
      </SettingsGroupCard>

      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.onboarding"
          label={intl.formatMessage({ id: "settings.onboarding" })}
          description={intl.formatMessage({
            id: "settings.onboardingDescription",
          })}
          control={
            <Button type="button" size="lg" variant="outline" onClick={onOpenOnboardingDialog}>
              {intl.formatMessage({ id: "settings.onboardingOpen" })}
            </Button>
          }
        />
      </SettingsGroupCard>
    </div>
  );
}

/**
 * Agent 回复语言（docs/i18n/agent-reply-language.md）。值由 Main 持有：经 platform.setReplyLanguage
 * 写入，Main 写盘后广播 settings-changed，`value` 随本机设置快照刷新。失焦或回车保存，Esc 恢复。
 * Web 远控没有这个平台方法，不写本机设置，只显示本机提示。
 */
function ReplyLanguageSetting({ value = "" }: { value?: string }) {
  const { intl } = useWitCodeIntl();
  const platform = usePlatform();
  const [draft, setDraft] = useState(value);
  // 已保存的值变化（保存成功后的快照刷新、其他窗口修改）时，草稿跟上。
  useEffect(() => {
    setDraft(value);
  }, [value]);

  const label = intl.formatMessage({ id: "settings.replyLanguage" });

  const commit = async () => {
    const next = draft.trim();
    setDraft(next);
    if (next === value) return;
    try {
      await platform.setReplyLanguage?.(next);
    } catch (error) {
      setDraft(value);
      logger.warn("[settings] 保存回复语言失败", { error: String(error) });
      toast(intl.formatMessage({ id: "settings.replyLanguageSaveError" }));
    }
  };

  // 不包外层元素：SettingsRow 靠 first:border-t-0 画行间分隔线，包一层会让它变成首行而丢掉上边框。
  return (
    <SettingsRow
      searchId="settings.replyLanguage"
      label={label}
      description={intl.formatMessage({ id: "settings.replyLanguageDescription" })}
      controlLayout="wide"
      control={
        platform.setReplyLanguage ? (
          <Input
            size="lg"
            value={draft}
            maxLength={REPLY_LANGUAGE_MAX_LENGTH}
            spellCheck={false}
            placeholder={intl.formatMessage({ id: "settings.replyLanguagePlaceholder" })}
            aria-label={label}
            data-testid={TID_SETTINGS_REPLY_LANGUAGE_INPUT}
            onChange={(event) => setDraft(event.currentTarget.value)}
            onBlur={() => void commit()}
            onKeyDown={(event) => {
              if (isImeComposingKeyEvent(event)) return;
              if (event.key === "Enter") {
                event.currentTarget.blur();
              } else if (event.key === "Escape") {
                event.preventDefault();
                setDraft(value);
              }
            }}
            className="w-full"
          />
        ) : (
          <p className="text-ui-sm leading-5 text-foreground-subtle">
            {intl.formatMessage({ id: "settings.replyLanguageLocalOnly" })}
          </p>
        )
      }
    />
  );
}

export interface UsageStatusBarSettingProps {
  enabled: boolean;
  onEnabledChange: (enabled: boolean) => void;
  /** 五项显示开关；缺省全开。 */
  display?: UsageStatusBarDisplay;
  onDisplayChange?: (display: UsageStatusBarDisplay) => void;
  /** 上下文窗口覆盖值；null = 自动（原生 > 模型目录 > 兜底）。 */
  contextWindow?: number | null;
  onContextWindowChange?: (value: number | null) => void;
  /** 状态条语言：auto 跟随应用语言，或强制中文 / English。 */
  language?: UsageStatusBarLanguage;
  onLanguageChange?: (language: UsageStatusBarLanguage) => void;
}

const USAGE_STATUS_BAR_ITEM_DEFS: readonly {
  key: UsageStatusBarItemKey;
  labelId: string;
  descriptionId: string;
}[] = [
  {
    key: "speed",
    labelId: "settings.usageStatusBar.showSpeed",
    descriptionId: "settings.usageStatusBar.showSpeedDescription",
  },
  {
    key: "context",
    labelId: "settings.usageStatusBar.showContext",
    descriptionId: "settings.usageStatusBar.showContextDescription",
  },
  {
    key: "session",
    labelId: "settings.usageStatusBar.showSession",
    descriptionId: "settings.usageStatusBar.showSessionDescription",
  },
  {
    key: "errors",
    labelId: "settings.usageStatusBar.showErrors",
    descriptionId: "settings.usageStatusBar.showErrorsDescription",
  },
  {
    key: "today",
    labelId: "settings.usageStatusBar.showToday",
    descriptionId: "settings.usageStatusBar.showTodayDescription",
  },
];

/**
 * 外观分区：输入框下方用量状态条设置（总开关、五项显示开关、上下文窗口、语言）。
 * 全部存于 renderer 本地偏好（zustand + localStorage），切换后立即生效并跨窗口广播，
 * 不写入 Agent 的 settings.json。
 */
export function UsageStatusBarSetting({
  enabled,
  onEnabledChange,
  display,
  onDisplayChange,
  contextWindow = null,
  onContextWindowChange,
  language = DEFAULT_USAGE_STATUS_BAR_LANGUAGE,
  onLanguageChange,
}: UsageStatusBarSettingProps) {
  const { intl } = useWitCodeIntl();
  const currentDisplay = display ?? DEFAULT_USAGE_STATUS_BAR_DISPLAY;
  const contextWindowValue = contextWindow ?? null;
  const [contextDraft, setContextDraft] = useState(() =>
    contextWindowValue === null ? "" : String(contextWindowValue),
  );
  const [contextError, setContextError] = useState(false);

  useEffect(() => {
    setContextDraft(contextWindowValue === null ? "" : String(contextWindowValue));
    setContextError(false);
  }, [contextWindowValue]);

  const commitContextWindow = () => {
    const trimmed = contextDraft.trim();
    if (trimmed === "") {
      setContextDraft("");
      setContextError(false);
      onContextWindowChange?.(null);
      return;
    }
    const parsed = parseUsageStatusBarContextWindow(trimmed);
    if (parsed === null) {
      setContextError(true);
      return;
    }
    setContextError(false);
    setContextDraft(String(parsed));
    onContextWindowChange?.(parsed);
  };

  return (
    <div className="space-y-6">
      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.usageStatusBar"
          label={intl.formatMessage({ id: "settings.usageStatusBar" })}
          description={intl.formatMessage({ id: "settings.usageStatusBarDescription" })}
          control={
            <Switch
              aria-label={intl.formatMessage({ id: "settings.usageStatusBar" })}
              checked={enabled}
              onCheckedChange={onEnabledChange}
            />
          }
        />
      </SettingsGroupCard>
      <SettingsGroupCard>
        <div className="border-b border-border px-4 py-3 text-ui-sm font-medium text-foreground-subtle">
          {intl.formatMessage({ id: "settings.usageStatusBarItems" })}
        </div>
        {USAGE_STATUS_BAR_ITEM_DEFS.map((item) => {
          const label = intl.formatMessage({ id: item.labelId });
          return (
            <SettingsRow
              key={item.key}
              label={label}
              description={intl.formatMessage({ id: item.descriptionId })}
              control={
                <Checkbox
                  aria-label={label}
                  checked={currentDisplay[item.key]}
                  onCheckedChange={(checked) => {
                    onDisplayChange?.(
                      toggleUsageStatusBarDisplay(currentDisplay, item.key, checked === true),
                    );
                  }}
                />
              }
            />
          );
        })}
      </SettingsGroupCard>
      <SettingsGroupCard>
        <SettingsRow
          label={intl.formatMessage({ id: "settings.usageStatusBar.contextWindow" })}
          description={intl.formatMessage({
            id: "settings.usageStatusBar.contextWindowDescription",
          })}
          detail={
            contextError ? (
              <p role="alert" className="text-ui-sm text-destructive">
                {intl.formatMessage({ id: "settings.usageStatusBar.contextWindowInvalid" })}
              </p>
            ) : undefined
          }
          control={
            <Input
              size="lg"
              value={contextDraft}
              inputMode="numeric"
              aria-label={intl.formatMessage({ id: "settings.usageStatusBar.contextWindow" })}
              aria-invalid={contextError || undefined}
              placeholder={intl.formatMessage({
                id: "settings.usageStatusBar.contextWindowPlaceholder",
              })}
              onChange={(event) => {
                setContextDraft(event.currentTarget.value);
                if (contextError) setContextError(false);
              }}
              onBlur={commitContextWindow}
              onKeyDown={(event) => {
                if (isImeComposingKeyEvent(event)) return;
                if (event.key === "Enter") {
                  event.currentTarget.blur();
                } else if (event.key === "Escape") {
                  event.preventDefault();
                  setContextDraft(contextWindowValue === null ? "" : String(contextWindowValue));
                  setContextError(false);
                }
              }}
              className="w-[180px]"
            />
          }
        />
      </SettingsGroupCard>
      <SettingsGroupCard>
        <SettingsRow
          label={intl.formatMessage({ id: "settings.usageStatusBar.language" })}
          description={intl.formatMessage({
            id: "settings.usageStatusBar.languageDescription",
          })}
          control={
            <Select
              value={language}
              onValueChange={(value) => {
                onLanguageChange?.(normalizeUsageStatusBarLanguage(value));
              }}
            >
              <SelectTrigger
                size="lg"
                className="w-[200px] min-w-0 justify-between"
                aria-label={intl.formatMessage({ id: "settings.usageStatusBar.language" })}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="auto">
                  {intl.formatMessage({ id: "settings.usageStatusBar.languageAuto" })}
                </SelectItem>
                <SelectItem value="zh">
                  {intl.formatMessage({ id: "settings.usageStatusBar.languageZh" })}
                </SelectItem>
                <SelectItem value="en">
                  {intl.formatMessage({ id: "settings.usageStatusBar.languageEn" })}
                </SelectItem>
              </SelectContent>
            </Select>
          }
        />
      </SettingsGroupCard>
    </div>
  );
}

export function AgentBehaviorSectionContent({
  toolSearchMode = DEFAULT_APP_TOOL_SEARCH_MODE,
  nativeSearchEnhancementsEnabled,
  totalTokensReminderEnabled = false,
  agentAlwaysBackgroundEnabled = true,
  messageStreamShowReasoning,
  messageStreamShowTodos,
  witcodeInteractionBehavior,
  askUserQuestionAutoResolutionEnabled = true,
  modelIoFullRetentionEnabled = false,
  onToolSearchModeChange,
  onNativeSearchEnhancementsEnabledChange,
  onTotalTokensReminderEnabledChange,
  onAgentAlwaysBackgroundEnabledChange,
  onMessageStreamShowReasoningChange,
  onMessageStreamShowTodosChange,
  onWitCodeInteractionBehaviorChange,
  onAskUserQuestionAutoResolutionEnabledChange = async () => {},
  onModelIoFullRetentionEnabledChange = async () => {},
  replyLanguage,
}: {
  toolSearchMode?: AppToolSearchMode;
  nativeSearchEnhancementsEnabled: boolean;
  totalTokensReminderEnabled?: boolean;
  agentAlwaysBackgroundEnabled?: boolean;
  messageStreamShowReasoning: boolean;
  messageStreamShowTodos: boolean;
  witcodeInteractionBehavior: WitCodeInteractionBehavior;
  askUserQuestionAutoResolutionEnabled?: boolean;
  modelIoFullRetentionEnabled?: boolean;
  onMessageStreamShowReasoningChange: (enabled: boolean) => Promise<void>;
  onMessageStreamShowTodosChange: (enabled: boolean) => Promise<void>;
  onWitCodeInteractionBehaviorChange: (behavior: WitCodeInteractionBehavior) => Promise<void>;
  onAskUserQuestionAutoResolutionEnabledChange?: (enabled: boolean) => Promise<void>;
  onModelIoFullRetentionEnabledChange?: (enabled: boolean) => Promise<void>;
  onToolSearchModeChange: (mode: AppToolSearchMode) => Promise<void>;
  onNativeSearchEnhancementsEnabledChange: (enabled: boolean) => Promise<void>;
  onTotalTokensReminderEnabledChange: (enabled: boolean) => Promise<void>;
  onAgentAlwaysBackgroundEnabledChange: (enabled: boolean) => Promise<void>;
  /** 本机设置快照里的 Agent 回复语言；写入走 Main（见 ReplyLanguageSetting）。 */
  replyLanguage?: string;
}) {
  const { intl } = useWitCodeIntl();
  const hasServices = Boolean(useOptionalServices());
  // Native/local 工具搜索尚属实验能力；off 时不提示，避免吓到只用完整工具目录的用户。
  const showToolSearchExperimentalNotice = toolSearchMode !== "off";

  return (
    <div className="space-y-4">
      <SettingsGroupCard>
        <SettingsRow
          searchId="settings.toolSearch"
          label={intl.formatMessage({ id: "settings.toolSearch" })}
          description={intl.formatMessage({ id: "settings.toolSearchDescription" })}
          detail={
            showToolSearchExperimentalNotice ? (
              <p className="text-ui-sm leading-5 text-foreground-subtle">
                {intl.formatMessage({ id: "settings.toolSearchExperimentalNotice" })}
              </p>
            ) : undefined
          }
          control={
            <Select
              value={toolSearchMode}
              onValueChange={(value) => {
                void onToolSearchModeChange(value as AppToolSearchMode);
              }}
            >
              <SelectTrigger
                size="lg"
                className="w-[260px] min-w-0 justify-between"
                data-testid={TID_SETTINGS_TOOL_SEARCH_SELECT}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {appToolSearchModeSchema.options.map((mode) => (
                  <SelectItem
                    key={mode}
                    value={mode}
                    data-testid={testId(TID_SETTINGS_TOOL_SEARCH_OPTION, mode)}
                  >
                    {intl.formatMessage({ id: `settings.toolSearch.${mode}` })}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          }
        />
        <SettingsRow
          searchId="settings.nativeSearchEnhancements"
          label={intl.formatMessage({
            id: "settings.nativeSearchEnhancements",
          })}
          description={intl.formatMessage({
            id: "settings.nativeSearchEnhancementsDescription",
          })}
          control={
            <Switch
              aria-label={intl.formatMessage({
                id: "settings.nativeSearchEnhancements",
              })}
              checked={nativeSearchEnhancementsEnabled}
              data-testid={TID_SETTINGS_NATIVE_SEARCH_SWITCH}
              onCheckedChange={(checked) => {
                void onNativeSearchEnhancementsEnabledChange(checked);
              }}
            />
          }
        />
        <SettingsRow
          searchId="settings.totalTokensReminder"
          label={intl.formatMessage({ id: "settings.totalTokensReminder" })}
          description={intl.formatMessage({ id: "settings.totalTokensReminderDescription" })}
          control={
            <Switch
              aria-label={intl.formatMessage({ id: "settings.totalTokensReminder" })}
              checked={totalTokensReminderEnabled}
              data-testid={TID_SETTINGS_TOTAL_TOKENS_REMINDER_SWITCH}
              onCheckedChange={(checked) => {
                void onTotalTokensReminderEnabledChange(checked);
              }}
            />
          }
        />
        <SettingsRow
          searchId="settings.agentAlwaysBackground"
          label={intl.formatMessage({ id: "settings.agentAlwaysBackground" })}
          description={intl.formatMessage({ id: "settings.agentAlwaysBackgroundDescription" })}
          control={
            <Switch
              aria-label={intl.formatMessage({ id: "settings.agentAlwaysBackground" })}
              checked={agentAlwaysBackgroundEnabled}
              data-testid={TID_SETTINGS_AGENT_ALWAYS_BACKGROUND_SWITCH}
              onCheckedChange={(checked) => {
                void onAgentAlwaysBackgroundEnabledChange(checked);
              }}
            />
          }
        />
      </SettingsGroupCard>

      <SettingsGroupCard>
        <ReplyLanguageSetting value={replyLanguage} />
        <SettingsRow
          searchId="settings.witcodeInteractionBehavior"
          label={intl.formatMessage({ id: "settings.witcodeInteractionBehavior" })}
          description={intl.formatMessage({
            id: "settings.witcodeInteractionBehaviorDescription",
          })}
          control={
            <Select
              value={witcodeInteractionBehavior}
              onValueChange={(value) => {
                void onWitCodeInteractionBehaviorChange(value as WitCodeInteractionBehavior);
              }}
            >
              <SelectTrigger size="lg" className="w-[260px] min-w-0 justify-between">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {WITCODE_INTERACTION_BEHAVIOR_OPTIONS.map((behavior) => (
                  <SelectItem key={behavior} value={behavior}>
                    {intl.formatMessage({
                      id: `settings.witcodeInteractionBehavior.option.${behavior}`,
                    })}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          }
        />
        <SettingsRow
          searchId="settings.askUserQuestionAutoResolution"
          label={intl.formatMessage({
            id: "settings.askUserQuestionAutoResolution",
          })}
          description={intl.formatMessage({
            id: "settings.askUserQuestionAutoResolutionDescription",
          })}
          control={
            <Switch
              aria-label={intl.formatMessage({
                id: "settings.askUserQuestionAutoResolution",
              })}
              checked={askUserQuestionAutoResolutionEnabled}
              data-testid={TID_SETTINGS_ASK_USER_QUESTION_AUTO_RESOLUTION_SWITCH}
              onCheckedChange={(checked) => {
                void onAskUserQuestionAutoResolutionEnabledChange(checked);
              }}
            />
          }
        />
        {/* docs/dynamic-workflow/launch.md「The user's choice」：服务端未提供时整行不渲染。 */}
        {hasServices ? <PluginAutoRecommendationSetting /> : null}
        {hasServices ? <DynamicWorkflowModeSetting /> : null}
        <SettingsRow
          searchId="settings.modelIoFullRetention"
          label={intl.formatMessage({ id: "settings.modelIoFullRetention" })}
          description={intl.formatMessage({
            id: "settings.modelIoFullRetentionDescription",
          })}
          control={
            <Switch
              aria-label={intl.formatMessage({ id: "settings.modelIoFullRetention" })}
              checked={modelIoFullRetentionEnabled}
              onCheckedChange={(checked) => {
                void onModelIoFullRetentionEnabledChange(checked);
              }}
            />
          }
        />
        <SettingsRow
          searchId="settings.messageStreamShowReasoning"
          label={intl.formatMessage({ id: "settings.messageStreamShowReasoning" })}
          description={intl.formatMessage({
            id: "settings.messageStreamShowReasoningDescription",
          })}
          control={
            <Switch
              aria-label={intl.formatMessage({ id: "settings.messageStreamShowReasoning" })}
              checked={messageStreamShowReasoning}
              onCheckedChange={(checked) => {
                void onMessageStreamShowReasoningChange(checked);
              }}
            />
          }
        />
        <SettingsRow
          searchId="settings.messageStreamShowTodos"
          label={intl.formatMessage({ id: "settings.messageStreamShowTodos" })}
          description={intl.formatMessage({
            id: "settings.messageStreamShowTodosDescription",
          })}
          control={
            <Switch
              aria-label={intl.formatMessage({ id: "settings.messageStreamShowTodos" })}
              checked={messageStreamShowTodos}
              onCheckedChange={(checked) => {
                void onMessageStreamShowTodosChange(checked);
              }}
            />
          }
        />
      </SettingsGroupCard>
    </div>
  );
}
