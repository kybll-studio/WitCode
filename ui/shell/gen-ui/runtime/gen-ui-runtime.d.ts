// Type declarations for runtime/gen-ui-runtime.js (single-file zero-dependency
// IIFE inlined into the sandbox document; imported directly by Node tests).
export interface GenUiRuntimeConstants {
  readonly PROTOCOL_VERSION: string;
  readonly APP_INFO: Readonly<{ name: string; version: string }>;
  readonly METHODS: Readonly<Record<string, string>>;
  readonly CONTEXT_KEYS: Readonly<Record<string, string>>;
  readonly GLOBALS_EVENT: string;
  readonly ERROR_EVENT: string;
  readonly INITIAL_STATE_ID: string;
  readonly GEN_UI_GLOBALS_EVENT: string;
  readonly GEN_UI_STATE_CONTEXT_KEY: string;
  readonly GEN_UI_TWEAK_CONTEXT_KEY: string;
  readonly GEN_UI_STYLE_CONTEXT_KEY: string;
  readonly GEN_UI_STATE_METHOD: string;
  readonly GEN_UI_FOLLOW_UP_METHOD: string;
  readonly GEN_UI_TWEAK_METHOD: string;
  readonly GEN_UI_PRESENTATION_METHOD: string;
  readonly GEN_UI_STATE_MAX_BYTES: number;
  readonly GEN_UI_INITIALIZE_METHOD: string;
  readonly GEN_UI_INITIALIZED_METHOD: string;
  readonly GEN_UI_HOST_CONTEXT_CHANGED_METHOD: string;
  readonly GEN_UI_SIZE_CHANGED_METHOD: string;
  readonly GEN_UI_OPEN_LINK_METHOD: string;
  readonly GEN_UI_RESOURCE_TEARDOWN_METHOD: string;
  readonly GEN_UI_PING_METHOD: string;
  readonly GEN_UI_ERROR_EVENT: string;
  readonly GEN_UI_INITIAL_STATE_ID: string;
}

export interface GenUiRuntimeHandle {
  readonly ready: Promise<unknown>;
  request(method: string, params?: unknown): Promise<unknown>;
  notify(method: string, params?: unknown): void;
  getState(): unknown;
  startContentSizeObserver(): void;
  stopContentSizeObserver(): void;
  dispose(): void;
}

export interface GenUiRuntimeFactory {
  readonly version: string;
  create(env: Record<string, unknown>): GenUiRuntimeHandle;
  readonly constants: GenUiRuntimeConstants;
}

declare global {
  // eslint-disable-next-line no-var
  var __witcodeGenUiRuntime: GenUiRuntimeFactory | undefined;
  // eslint-disable-next-line no-var
  var __witcodeGenUi: GenUiRuntimeHandle | undefined;
}
