import { describe, expect, it, vi } from "vitest";
import {
  CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE,
  CONVERSATION_CONTENT_WIDTH_STORAGE_KEY,
  DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
  MAX_CONVERSATION_CONTENT_WIDTH_PX,
  MIN_CONVERSATION_CONTENT_WIDTH_PX,
} from "@/v4/conversationLayout.js";
import {
  applyConversationContentWidthPx,
  createConversationWidthPreferenceStore,
  parseConversationContentWidthStorageValue,
  persistConversationContentWidthPx,
  readConversationContentWidthPx,
  type BroadcastChannelLike,
  type StorageEventLike,
  type WindowStorageTarget,
} from "@/lib/conversationWidthPreferences.js";

function createMemoryStorage(initial: Record<string, string> = {}) {
  const entries = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => entries.get(key) ?? null,
    setItem: (key: string, value: string) => {
      entries.set(key, value);
    },
    raw: (key: string) => entries.get(key) ?? null,
    entries,
  };
}

function createFakeWindow() {
  const listeners = new Map<string, Set<(event: StorageEventLike) => void>>();
  const target: WindowStorageTarget = {
    addEventListener: (type, listener) => {
      const bucket = listeners.get(type) ?? new Set();
      bucket.add(listener);
      listeners.set(type, bucket);
    },
    removeEventListener: (type, listener) => {
      listeners.get(type)?.delete(listener);
    },
  };
  return {
    target,
    listenerCount: (type: string) => listeners.get(type)?.size ?? 0,
    dispatchStorage: (event: StorageEventLike) => {
      for (const listener of [...(listeners.get("storage") ?? [])]) listener(event);
    },
  };
}

function createFakeBroadcastChannel() {
  const listeners = new Set<(event: { data: unknown }) => void>();
  const posted: unknown[] = [];
  let closed = false;
  const channel: BroadcastChannelLike = {
    postMessage: (message) => {
      posted.push(message);
    },
    addEventListener: (_type, listener) => {
      listeners.add(listener);
    },
    removeEventListener: (_type, listener) => {
      listeners.delete(listener);
    },
    close: () => {
      closed = true;
    },
  };
  return {
    channel,
    posted,
    listenerCount: () => listeners.size,
    isClosed: () => closed,
    receive: (data: unknown) => {
      for (const listener of [...listeners]) listener({ data });
    },
  };
}

function createStyleTarget() {
  const properties = new Map<string, string>();
  return {
    setProperty: vi.fn((name: string, value: string) => {
      properties.set(name, value);
    }),
    getPropertyValue: (name: string) => properties.get(name) ?? "",
  };
}

describe("conversation width storage helpers", () => {
  it("parses stored values with default fallback and range clamping", () => {
    expect(parseConversationContentWidthStorageValue(null)).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(parseConversationContentWidthStorageValue("")).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(parseConversationContentWidthStorageValue("broken")).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(parseConversationContentWidthStorageValue("100")).toBe(
      MIN_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(parseConversationContentWidthStorageValue("5000")).toBe(
      MAX_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(parseConversationContentWidthStorageValue("1040")).toBe(1040);
  });

  it("reads, persists and applies the normalized CSS variable", () => {
    const storage = createMemoryStorage();
    expect(readConversationContentWidthPx(storage)).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);

    expect(persistConversationContentWidthPx(1500, storage)).toBe(
      MAX_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(storage.raw(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY)).toBe("1280");
    expect(readConversationContentWidthPx(storage)).toBe(MAX_CONVERSATION_CONTENT_WIDTH_PX);

    const style = createStyleTarget();
    expect(applyConversationContentWidthPx(860, style)).toBe(860);
    expect(style.setProperty).toHaveBeenCalledWith(
      CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE,
      "860px",
    );
  });

  it("does not throw when storage or style access fails", () => {
    const throwingStorage = {
      getItem: () => {
        throw new Error("denied");
      },
      setItem: () => {
        throw new Error("denied");
      },
    };
    expect(readConversationContentWidthPx(throwingStorage)).toBe(
      DEFAULT_CONVERSATION_CONTENT_WIDTH_PX,
    );
    expect(persistConversationContentWidthPx(960, throwingStorage)).toBe(960);
    const throwingStyle = {
      setProperty: () => {
        throw new Error("denied");
      },
    };
    expect(applyConversationContentWidthPx(960, throwingStyle)).toBe(960);
  });
});

describe("createConversationWidthPreferenceStore", () => {
  it("initializes from localStorage, applies the root CSS variable and notifies updates", () => {
    const storage = createMemoryStorage({
      [CONVERSATION_CONTENT_WIDTH_STORAGE_KEY]: "1040",
    });
    const style = createStyleTarget();
    const store = createConversationWidthPreferenceStore({
      storage,
      styleTarget: style,
      windowTarget: null,
      broadcastChannel: null,
    });

    expect(store.getSnapshot()).toBe(1040);
    expect(style.getPropertyValue(CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE)).toBe("1040px");

    const listener = vi.fn();
    const unsubscribe = store.subscribe(listener);
    expect(store.setWidthPx(1500)).toBe(MAX_CONVERSATION_CONTENT_WIDTH_PX);
    expect(store.getSnapshot()).toBe(MAX_CONVERSATION_CONTENT_WIDTH_PX);
    expect(storage.raw(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY)).toBe("1280");
    expect(style.getPropertyValue(CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE)).toBe("1280px");
    expect(listener).toHaveBeenCalledTimes(1);

    // 相同值不重复通知。
    store.setWidthPx(1280);
    expect(listener).toHaveBeenCalledTimes(1);

    expect(store.reset()).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);
    expect(store.getSnapshot()).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);
    expect(storage.raw(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY)).toBe("880");
    expect(listener).toHaveBeenCalledTimes(2);
    unsubscribe();
  });

  it("syncs from another window's storage event and ignores unrelated keys", () => {
    const storage = createMemoryStorage();
    const style = createStyleTarget();
    const fakeWindow = createFakeWindow();
    const store = createConversationWidthPreferenceStore({
      storage,
      styleTarget: style,
      windowTarget: fakeWindow.target,
      broadcastChannel: null,
    });
    const listener = vi.fn();
    const unsubscribe = store.subscribe(listener);
    expect(fakeWindow.listenerCount("storage")).toBe(1);

    fakeWindow.dispatchStorage({ key: "other-key", newValue: "640" });
    expect(store.getSnapshot()).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);
    expect(listener).not.toHaveBeenCalled();

    fakeWindow.dispatchStorage({
      key: CONVERSATION_CONTENT_WIDTH_STORAGE_KEY,
      newValue: "760",
    });
    expect(store.getSnapshot()).toBe(760);
    expect(style.getPropertyValue(CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE)).toBe("760px");
    expect(listener).toHaveBeenCalledTimes(1);

    fakeWindow.dispatchStorage({
      key: CONVERSATION_CONTENT_WIDTH_STORAGE_KEY,
      newValue: null,
    });
    expect(store.getSnapshot()).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);
    expect(listener).toHaveBeenCalledTimes(2);

    unsubscribe();
    expect(fakeWindow.listenerCount("storage")).toBe(0);
  });

  it("syncs over BroadcastChannel and broadcasts local changes", () => {
    const storage = createMemoryStorage();
    const style = createStyleTarget();
    const fakeWindow = createFakeWindow();
    const fakeBroadcast = createFakeBroadcastChannel();
    const store = createConversationWidthPreferenceStore({
      storage,
      styleTarget: style,
      windowTarget: fakeWindow.target,
      broadcastChannel: fakeBroadcast.channel,
    });
    const listener = vi.fn();
    const unsubscribe = store.subscribe(listener);
    expect(fakeBroadcast.listenerCount()).toBe(1);

    store.setWidthPx(920);
    expect(fakeBroadcast.posted).toEqual([
      { type: "conversation-content-width", widthPx: 920 },
    ]);

    fakeBroadcast.receive({ type: "conversation-content-width", widthPx: 1120 });
    expect(store.getSnapshot()).toBe(1120);
    expect(style.getPropertyValue(CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE)).toBe("1120px");
    expect(listener).toHaveBeenCalledTimes(2);

    fakeBroadcast.receive({ type: "unrelated", widthPx: 600 });
    expect(store.getSnapshot()).toBe(1120);

    unsubscribe();
    expect(fakeBroadcast.listenerCount()).toBe(0);
    store.dispose();
    expect(fakeBroadcast.isClosed()).toBe(true);
  });

  it("catches up from localStorage when subscribing after another window changed it", () => {
    const storage = createMemoryStorage();
    const style = createStyleTarget();
    const store = createConversationWidthPreferenceStore({
      storage,
      styleTarget: style,
      windowTarget: null,
      broadcastChannel: null,
    });
    expect(store.getSnapshot()).toBe(DEFAULT_CONVERSATION_CONTENT_WIDTH_PX);

    storage.setItem(CONVERSATION_CONTENT_WIDTH_STORAGE_KEY, "940");
    const listener = vi.fn();
    store.subscribe(listener);
    expect(store.getSnapshot()).toBe(940);
    expect(style.getPropertyValue(CONVERSATION_CONTENT_WIDTH_CSS_VARIABLE)).toBe("940px");
    expect(listener).not.toHaveBeenCalled();
  });
});
