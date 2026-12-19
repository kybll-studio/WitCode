import { describe, expect, it } from "vitest";
import {
  applyBrowserUseSidePaneStateEvent,
  type BrowserSidePaneTab,
  type BrowserUseSidePaneTab,
  type WorkspaceSidePaneState,
} from "@/lib/workspaceSidePane.js";

const WORKSPACE_KEY = "ws-1";
const SESSION_ID = "task-1";

function createState(): {
  humanTab: BrowserSidePaneTab;
  browserUseTab: BrowserUseSidePaneTab;
  state: WorkspaceSidePaneState;
} {
  const humanTab: BrowserSidePaneTab = {
    id: "human-tab-1",
    type: "browser",
    ownerTaskId: SESSION_ID,
    workspaceKey: WORKSPACE_KEY,
    title: "Old title",
  };
  const browserUseTab: BrowserUseSidePaneTab = {
    id: "browser-use:agent-tab-1",
    type: "browser-use",
    ownerTaskId: SESSION_ID,
    workspaceKey: WORKSPACE_KEY,
    sessionId: SESSION_ID,
    tabId: "agent-tab-1",
    browserId: "browser-1",
    browserGeneration: 1,
    title: "Agent old title",
  };
  return {
    humanTab,
    browserUseTab,
    state: { tabs: [humanTab, browserUseTab], activeTabId: humanTab.id },
  };
}

const humanEvent = {
  workspaceKey: WORKSPACE_KEY,
  sessionId: SESSION_ID,
  tabId: "human-tab-1",
  loading: false,
  canGoBack: true,
  canGoForward: false,
  url: "https://example.test/page",
  title: "Example page",
};

describe("applyBrowserUseSidePaneStateEvent", () => {
  it("updates human browser tab viewState and title from the authoritative event", () => {
    const { state, humanTab } = createState();
    const next = applyBrowserUseSidePaneStateEvent(state, humanEvent);
    expect(next).not.toBe(state);
    const tab = next!.tabs.find((item) => item.id === humanTab.id) as BrowserSidePaneTab;
    expect(tab.viewState).toEqual({
      url: "https://example.test/page",
      title: "Example page",
      loading: false,
      canGoBack: true,
      canGoForward: false,
    });
    expect(tab.title).toBe("Example page");
  });

  it("keeps the existing human title when the event has no non-empty title", () => {
    const { state, humanTab } = createState();
    const next = applyBrowserUseSidePaneStateEvent(state, {
      ...humanEvent,
      title: "",
      canGoBack: false,
    });
    const tab = next!.tabs.find((item) => item.id === humanTab.id) as BrowserSidePaneTab;
    expect(tab.viewState?.title).toBeUndefined();
    expect(tab.title).toBe("Old title");
  });

  it("rejects mismatched workspaceKey, sessionId or tabId without touching state", () => {
    const { state } = createState();
    for (const event of [
      { ...humanEvent, workspaceKey: "ws-other" },
      { ...humanEvent, sessionId: "task-other" },
      { ...humanEvent, tabId: "human-tab-other" },
    ]) {
      expect(applyBrowserUseSidePaneStateEvent(state, event)).toBe(state);
    }
  });

  it("matches a human tab without browser identity fields", () => {
    const { state, humanTab } = createState();
    const next = applyBrowserUseSidePaneStateEvent(state, humanEvent);
    const tab = next!.tabs.find((item) => item.id === humanTab.id) as BrowserSidePaneTab;
    expect(tab.type).toBe("browser");
    expect(tab.viewState?.canGoBack).toBe(true);
  });

  it("keeps browser-use matching and title-clearing semantics", () => {
    const { state, browserUseTab } = createState();
    const next = applyBrowserUseSidePaneStateEvent(state, {
      workspaceKey: WORKSPACE_KEY,
      sessionId: SESSION_ID,
      tabId: "agent-tab-1",
      browserId: "browser-1",
      browserGeneration: 1,
      loading: true,
      canGoBack: false,
      canGoForward: true,
      url: "https://agent.example.test/",
    });
    const tab = next!.tabs.find(
      (item) => item.id === browserUseTab.id,
    ) as BrowserUseSidePaneTab;
    expect(tab.viewState).toEqual({
      url: "https://agent.example.test/",
      loading: true,
      canGoBack: false,
      canGoForward: true,
    });
    expect(tab.title).toBeNull();
  });

  it("returns the same state object when nothing changed", () => {
    const { state, humanTab } = createState();
    const first = applyBrowserUseSidePaneStateEvent(state, humanEvent);
    expect(applyBrowserUseSidePaneStateEvent(first, humanEvent)).toBe(first);
    expect(first!.activeTabId).toBe(humanTab.id);
  });
});