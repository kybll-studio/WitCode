import { useSyncExternalStore } from "react";
import {
  CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE,
  CONVERSATION_CONTENT_WIDTH_STORAGE_KEY,
  DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
  normalizeConversationContentWidthPx,
} from "@/v4/conversationLayout.js";

export interface ConversationWidthStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

interface CssCustomPropertyTarget {
  setProperty(name: string, value: string): void;
}

export interface StorageEventLike {
  key: string | null;
  newValue: string | null;
}

export interface WindowStorageTarget {
  addEventListener(type: "storage", listener: (event: StorageEventLike) => void): void;
  removeEventListener(type: "storage", listener: (event: StorageEventLike) => void): void;
}

export interface BroadcastChannelLike {
  postMessage(message: unknown): void;
  addEventListener(type: "message", listener: (event: { data: unknown }) => void): void;
  removeEventListener(type: "message", listener: (event: { data: unknown }) => void): void;
  close?(): void;
}

export interface ConversationWidthPreferenceStoreOptions {
  storage?: ConversationWidthStorage | null;
  styleTarget?: CssCustomPropertyTarget | null;
  windowTarget?: WindowStorageTarget | null;
  broadcastChannel?: BroadcastChannelLike | null;
}

const BROADCAST_CHANNEL_NAME = "witcode-conversation-content-width";
const BROADCAST_MESSAGE_TYPE = "conversation-content-width";

function getBrowserStorage(): ConversationWidthStorage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

function getRootStyleTarget(): CssCustomPropertyTarget | null {
  try {
    return typeof document === "undefined" ? null : (document.documentElement?.style ?? null);
  } catch {
    return null;
  }
}

function getBrowserWindowTarget(): WindowStorageTarget | null {
  return typeof window === "undefined" ? null : (window as unknown as WindowStorageTarget);
}

function createBrowserBroadcastChannel(): BroadcastChannelLike | null {
  if (typeof window === "undefined" || typeof BroadcastChannel === "undefined") {
    return null;
  }
  try {
    return new BroadcastChannel(
      BROADCAST_CHANNEL_NAME,
    ) as unknown as BroadcastChannelLike;
  } catch {
    return null;
  }
}

export function parseConversationContentWidthStorageValue(raw: string | null): number {
  if (raw === null || raw.trim() === "") {
    return DEFAULT_CONVERSATION_CONTENT_WIDTH_PX;
  }
  const parsed = Number(raw);
  return Number.isFinite(parsed)
    ? normalizeConversationContentWidthPx(parsed)
    : DEFAULT_CONVERSATION_CONTENT_WIDTH_PX;
}

export function readConversationContentWidthPx(
  storage: ConversationWidthStorage | null = getBrowserStorage(),
): number {
  try {
    return parseConversationContentWidthStorageValue(
      storage?.getItem(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY) ?? null,
    );
  } catch {
    return DEFAULT_CONVERSATION_CONTENT_WIDTH_PX;
  }
}

export function persistConversationContentWidthPx(
  widthPx: number,
  storage: ConversationWidthStorage | null = getBrowserStorage(),
): number {
  const normalized = normalizeConversationContentWidthPx(widthPx);
  try {
    storage?.setItem(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY, String(normalized));
  } catch {
    // 隐私模式或受限 WebView 可能禁用 localStorage；偏好写入失败不能阻断拖动。
  }
  return normalized;
}

export function applyConversationContentWidthPx(
  widthPx: number,
  styleTarget: CssCustomPropertyTarget | null = getRootStyleTarget(),
): number {
  const normalized = normalizeConversationContentWidthPx(widthPx);
  try {
    styleTarget?.setProperty(CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE, `${normalized}px`);
  } catch {
    // 无 DOM 或样式目标不可写时保持内存偏好；组件内联变量仍会生效。
  }
  return normalized;
}

/**
 * 独立于全局 store 的宽度偏好：localStorage 持久化 + useSyncExternalStore 订阅，
 * 并通过 storage 事件与同源 BroadcastChannel 同步其他窗口。
 */
export function createConversationWidthPreferenceStore(
  options: ConversationWidthPreferenceStoreOptions = {},
) {
  const storage = options.storage !== undefined ? options.storage : getBrowserStorage();
  const styleTarget =
    options.styleTarget !== undefined ? options.styleTarget : getRootStyleTarget();
  const windowTarget =
    options.windowTarget !== undefined ? options.windowTarget : getBrowserWindowTarget();
  const broadcastChannel =
    options.broadcastChannel !== undefined
      ? options.broadcastChannel
      : createBrowserBroadcastChannel();

  let currentWidthPx = readConversationContentWidthPx(storage);
  applyConversationContentWidthPx(currentWidthPx, styleTarget);
  const listeners = new Set<() => void>();
  let listening = false;

  const emit = () => {
    for (const listener of [...listeners]) listener();
  };

  const applyIncomingWidth = (value: unknown) => {
    if (value === null || value === undefined) return;
    const numeric = typeof value === "number" ? value : Number(value);
    if (!Number.isFinite(numeric)) return;
    const normalized = normalizeConversationContentWidthPx(numeric);
    applyConversationContentWidthPx(normalized, styleTarget);
    persistConversationContentWidthPx(normalized, storage);
    if (normalized === currentWidthPx) return;
    currentWidthPx = normalized;
    emit();
  };

  const handleStorage = (event: StorageEventLike) => {
    if (event.key !== null && event.key !== CONVERSATION_CONTENT_WIDTH_STORAGE_KEY) {
      return;
    }
    applyIncomingWidth(parseConversationContentWidthStorageValue(event.newValue));
  };

  const handleBroadcast = (event: { data: unknown }) => {
    const data = event.data;
    if (typeof data === "number") {
      applyIncomingWidth(data);
      return;
    }
    if (typeof data === "string") {
      applyIncomingWidth(data);
      return;
    }
    if (
      data &&
      typeof data === "object" &&
      "type" in data &&
      (data as { type?: unknown }).type === BROADCAST_MESSAGE_TYPE &&
      "widthPx" in data
    ) {
      applyIncomingWidth((data as { widthPx?: unknown }).widthPx);
    }
  };

  const startListening = () => {
    if (listening) return;
    listening = true;
    windowTarget?.addEventListener("storage", handleStorage);
    broadcastChannel?.addEventListener("message", handleBroadcast);
  };

  const stopListening = () => {
    if (!listening) return;
    listening = false;
    windowTarget?.removeEventListener("storage", handleStorage);
    broadcastChannel?.removeEventListener("message", handleBroadcast);
  };

  const setWidthPx = (widthPx: number): number => {
    const normalized = normalizeConversationContentWidthPx(widthPx);
    persistConversationContentWidthPx(normalized, storage);
    applyConversationContentWidthPx(normalized, styleTarget);
    const changed = normalized !== currentWidthPx;
    currentWidthPx = normalized;
    if (changed) {
      emit();
      try {
        broadcastChannel?.postMessage({
          type: BROADCAST_MESSAGE_TYPE,
          widthPx: normalized,
        });
      } catch {
        // 广播失败不影响本窗口实时生效与本地持久化。
      }
    }
    return normalized;
  };

  const reset = () => setWidthPx(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);

  const getSnapshot = () => currentWidthPx;

  const subscribe = (listener: () => void) => {
    if (listeners.size === 0) {
      startListening();
      // 订阅挂载前窗口可能在后台被其他窗口修改过，补读一次存储。
      // React 在 subscribe 返回后会立刻重读 getSnapshot，无需在这里同步通知新订阅者；
      // 读取失败（受限 WebView）时不覆盖内存里已经生效的偏好。
      try {
        const raw = storage?.getItem(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY) ?? null;
        if (raw !== null) {
          const normalized = parseConversationContentWidthStorageValue(raw);
          applyConversationContentWidthPx(normalized, styleTarget);
          currentWidthPx = normalized;
        }
      } catch {
        // 存储不可访问时保留当前内存值。
      }
    }
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
      if (listeners.size === 0) stopListening();
    };
  };

  const dispose = () => {
    stopListening();
    listeners.clear();
    try {
      broadcastChannel?.close?.();
    } catch {
      // 忽略关闭失败。
    }
  };

  return {
    getSnapshot,
    subscribe,
    setWidthPx,
    reset,
    dispose,
  };
}

export const conversationWidthPreference = createConversationWidthPreferenceStore();

export function useConversationContentWidthPx(): number {
  return useSyncExternalStore(
    conversationWidthPreference.subscribe,
    conversationWidthPreference.getSnapshot,
    conversationWidthPreference.getSnapshot,
  );
}

export function setConversationContentWidthPx(widthPx: number): number {
  return conversationWidthPreference.setWidthPx(widthPx);
}

export function resetConversationContentWidthPx(): number {
  return conversationWidthPreference.reset();
}
