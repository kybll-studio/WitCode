// WitCode extension host bootstrap + plugin SDK (standalone Node, zero npm deps).
//
// Mirrors the vendor extension-host runtime semantics:
//   - ui/vendor/witcode/shared/src/extension-host/*
//   - the upstream reference checkout under packages/desktop/src/extension-host/*
// Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout. stdout is reserved
// for protocol frames; all diagnostics go over `extension-host/log` or stderr.

import { createInterface } from "node:readline";
import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import fs from "node:fs";
import fsp from "node:fs/promises";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { format } from "node:util";

const realExit = process.exit.bind(process);
const realStdoutWrite = process.stdout.write.bind(process.stdout);
const realStderrWrite = process.stderr.write.bind(process.stderr);

const MCP_APPS_RESOURCE_MIME_TYPE = "text/html;profile=mcp-app";
const DEFAULT_RESOURCE_MIME_TYPE = "text/plain";
const ACTIVATION_TIMEOUT_MS = 10_000;
const DEACTIVATE_BUDGET_MS = 1_000;
const EXTENSION_VIEW_REQUEST_METHODS = new Set([
  "tools/list",
  "tools/call",
  "resources/list",
  "resources/templates/list",
  "resources/read",
  "resources/subscribe",
  "resources/unsubscribe",
]);
const SLOT_TEXT_MAX_LENGTH = 40;
const SLOT_TOOLTIP_MAX_LENGTH = 200;
const SLOT_BADGE_MAX_COUNT = 9999;
const SLOT_VALUE_FIELDS = ["text", "tooltip", "visible", "badge"];
const ACTIVATION_HOLD_MESSAGE =
  "the agent did not report the plugin data path; update WitCode";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

class ExtensionError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "ExtensionError";
    this.code = code;
  }
}

function describe(error) {
  return error instanceof Error ? error.message : String(error);
}

function describeError(error) {
  return error instanceof Error ? (error.stack ?? error.message) : String(error);
}

function errorToWire(error) {
  if (error instanceof ExtensionError) {
    return { code: error.code, message: error.message };
  }
  if (
    error &&
    typeof error === "object" &&
    typeof error.code === "string" &&
    typeof error.message === "string"
  ) {
    return { code: error.code, message: error.message };
  }
  return { code: "internal", message: describe(error) };
}

// ---------------------------------------------------------------------------
// Transport (JSON-RPC 2.0 over newline-delimited stdio)
// ---------------------------------------------------------------------------

const writeCaptured = (chunk) => {
  try {
    return realStdoutWrite(chunk);
  } catch {
    return false;
  }
};

function writeLine(object) {
  let line;
  try {
    line = JSON.stringify(object);
  } catch (error) {
    line = JSON.stringify({
      jsonrpc: "2.0",
      id: 0,
      error: { code: "internal", message: `failed to encode message: ${describe(error)}` },
    });
  }
  writeCaptured(`${line}\n`);
}

function sendNotification(method, params) {
  writeLine({ jsonrpc: "2.0", method, params: params === undefined ? null : params });
}

let nextHostRequestId = 1;
const pendingHostRequests = new Map();

function sendRequest(method, params) {
  const id = nextHostRequestId++;
  return new Promise((resolvePromise, rejectPromise) => {
    pendingHostRequests.set(id, { resolve: resolvePromise, reject: rejectPromise });
    writeLine({ jsonrpc: "2.0", id, method, params: params === undefined ? null : params });
  });
}

function respondResult(id, result) {
  writeLine({ jsonrpc: "2.0", id, result: result === undefined ? null : result });
}

function respondError(id, error) {
  writeLine({ jsonrpc: "2.0", id, error: errorToWire(error) });
}

function handleResponse(message) {
  const pending = pendingHostRequests.get(message.id);
  if (!pending) return;
  pendingHostRequests.delete(message.id);
  if (message.error !== undefined) {
    const code = typeof message.error?.code === "string" ? message.error.code : "internal";
    const text =
      typeof message.error?.message === "string" ? message.error.message : "host request failed";
    pending.reject(new ExtensionError(code, text));
  } else {
    pending.resolve(message.result);
  }
}

// ---------------------------------------------------------------------------
// Runtime guards & attribution
// ---------------------------------------------------------------------------

const attribution = new AsyncLocalStorage();
const pluginRoots = new Map();

function hostLog(level, message, pluginId) {
  sendNotification("extension-host/log", {
    level,
    message,
    ...(pluginId ? { pluginId } : {}),
  });
}

function formatLogArgs(args) {
  return format(...args);
}

function runAsPlugin(pluginId, fn) {
  return attribution.run({ pluginId }, fn);
}

function normalizeRoot(rootPath) {
  return rootPath.endsWith(path.sep) ? rootPath : `${rootPath}${path.sep}`;
}

function registerPluginRoot(rootPath, pluginId) {
  pluginRoots.set(normalizeRoot(rootPath), pluginId);
}

function unregisterPluginRoot(rootPath) {
  pluginRoots.delete(normalizeRoot(rootPath));
}

function normalizeForMatch(value) {
  const slashed = value.replace(/\\/g, "/");
  return process.platform === "win32" ? slashed.toLowerCase() : slashed;
}

function attributeError(error) {
  const current = attribution.getStore()?.pluginId;
  if (current) return current;
  const stack = error instanceof Error ? (error.stack ?? "") : "";
  if (!stack) return undefined;
  let decoded = stack;
  try {
    decoded = decodeURIComponent(stack);
  } catch {
    // Keep the raw stack when it is not valid URI encoding.
  }
  const normalizedStack = normalizeForMatch(decoded);
  for (const [root, pluginId] of pluginRoots) {
    if (normalizedStack.includes(normalizeForMatch(root))) return pluginId;
  }
  return undefined;
}

function exitHost(code) {
  realExit(code);
}

function installRuntimeGuards() {
  process.exit = (code) => {
    throw new ExtensionError("internal", `process.exit(${code ?? ""}) is not allowed in extensions`);
  };
  attributeConsole();
  process.on("uncaughtException", (error) => {
    const pluginId = attributeError(error);
    hostLog("error", `uncaught exception: ${describeError(error)}`, pluginId);
  });
  process.on("unhandledRejection", (reason) => {
    const pluginId = attributeError(reason);
    hostLog("error", `unhandled rejection: ${describeError(reason)}`, pluginId);
  });
  process.stdout.on("error", () => {});
  process.stderr.on("error", () => {});
}

function attributeConsole() {
  const levels = {
    debug: "info",
    log: "info",
    info: "info",
    warn: "warn",
    error: "error",
  };
  for (const [method, level] of Object.entries(levels)) {
    console[method] = (...args) => {
      const pluginId = attribution.getStore()?.pluginId;
      if (pluginId) {
        hostLog(level, formatLogArgs(args), pluginId);
      } else {
        try {
          realStderrWrite(`${formatLogArgs(args)}\n`);
        } catch {
          // stderr closed; drop.
        }
      }
    };
  }
}

async function enableEnvironmentProxy() {
  const env = process.env;
  const configured = Boolean(
    env.https_proxy || env.HTTPS_PROXY || env.http_proxy || env.HTTP_PROXY,
  );
  if (!configured) {
    hostLog("info", "environment proxy: not configured");
    return;
  }
  try {
    const http = await import("node:http");
    if (typeof http.setGlobalProxyFromEnv !== "function") {
      hostLog("warn", "environment proxy: not enabled (setGlobalProxyFromEnv is unavailable in this Node.js)");
      return;
    }
    http.setGlobalProxyFromEnv(env);
    hostLog(
      "info",
      `environment proxy: enabled noProxy=${env.no_proxy || env.NO_PROXY ? "set" : "unset"}`,
    );
  } catch (error) {
    const code = error && typeof error === "object" ? error.code : undefined;
    hostLog(
      "warn",
      `environment proxy: not enabled (${typeof code === "string" ? code : "error"})`,
    );
  }
}

// ---------------------------------------------------------------------------
// Small validation helpers
// ---------------------------------------------------------------------------

function isPlainObject(value) {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

const LOCAL_ID_PATTERN = /^[a-z0-9._-]{1,64}$/;

function isLocalId(value) {
  return typeof value === "string" && LOCAL_ID_PATTERN.test(value);
}

function extensionGlobalId(pluginId, localId) {
  return `${pluginId}/${localId}`;
}

function deepFreeze(value) {
  for (const key of Object.keys(value)) {
    const child = value[key];
    if (child && typeof child === "object" && !Object.isFrozen(child)) deepFreeze(child);
  }
  return Object.freeze(value);
}

function rejectUnknownKeys(object, allowed, what) {
  for (const key of Object.keys(object)) {
    if (!allowed.includes(key)) {
      throw new ExtensionError("invalid-input", `${what}: unknown field: ${key}`);
    }
  }
}

function validateWorkspaceRef(value, what) {
  if (!isPlainObject(value)) {
    throw new ExtensionError("invalid-input", `${what}: workspace must be an object`);
  }
  rejectUnknownKeys(value, ["workspacePath", "workspaceIdentity"], `${what}.workspace`);
  if (typeof value.workspacePath !== "string" || value.workspacePath.length === 0) {
    throw new ExtensionError("invalid-input", `${what}.workspace.workspacePath must be a non-empty string`);
  }
  if (
    value.workspaceIdentity !== undefined &&
    (typeof value.workspaceIdentity !== "string" || value.workspaceIdentity.length === 0)
  ) {
    throw new ExtensionError("invalid-input", `${what}.workspace.workspaceIdentity must be a non-empty string`);
  }
  return value;
}

function validateResolvedScope(scope, what = "scope") {
  if (!isPlainObject(scope)) {
    throw new ExtensionError("invalid-input", `${what} must be a resolved scope object`);
  }
  if (scope.kind === "app") {
    rejectUnknownKeys(scope, ["kind"], what);
    return scope;
  }
  if (scope.kind === "workspace") {
    rejectUnknownKeys(scope, ["kind", "workspace"], what);
    validateWorkspaceRef(scope.workspace, what);
    return scope;
  }
  if (scope.kind === "session") {
    rejectUnknownKeys(scope, ["kind", "workspace", "sessionId"], what);
    validateWorkspaceRef(scope.workspace, what);
    if (
      typeof scope.sessionId !== "string" ||
      scope.sessionId.length === 0 ||
      scope.sessionId.length > 200
    ) {
      throw new ExtensionError("invalid-input", `${what}.sessionId must be a non-empty string of at most 200 characters`);
    }
    return scope;
  }
  throw new ExtensionError("invalid-input", `${what}.kind must be app, workspace or session`);
}

function validateScopeInput(scope, what = "scope") {
  if (scope === undefined || scope === "app") return;
  if (!isPlainObject(scope)) {
    throw new ExtensionError("invalid-input", `${what} must be "app" or an object`);
  }
  const keys = Object.keys(scope);
  if (keys.length === 1 && keys[0] === "workspace") {
    validateWorkspaceRef(scope.workspace, what);
    return;
  }
  if (keys.length === 1 && keys[0] === "sessionId") {
    if (
      typeof scope.sessionId !== "string" ||
      scope.sessionId.length === 0 ||
      scope.sessionId.length > 200
    ) {
      throw new ExtensionError("invalid-input", `${what}.sessionId must be a non-empty string of at most 200 characters`);
    }
    return;
  }
  throw new ExtensionError("invalid-input", `${what} must be "app", { workspace } or { sessionId }`);
}

function slotScopeKey(scope) {
  if (scope === undefined || scope === "app") return "app";
  if (isPlainObject(scope) && "sessionId" in scope) return `session:${scope.sessionId}`;
  const workspace = scope.workspace;
  return `ws:${workspace.workspaceIdentity?.trim() || workspace.workspacePath}`;
}

function isValidBadge(value) {
  return (
    value === "dot" ||
    (typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= SLOT_BADGE_MAX_COUNT)
  );
}

function validateSlotPatch(patch) {
  if (!isPlainObject(patch)) {
    throw new ExtensionError("invalid-input", "slots.update patch: patch must be an object");
  }
  rejectUnknownKeys(patch, SLOT_VALUE_FIELDS, "slots.update patch");
  const parsed = {};
  if ("text" in patch && patch.text !== undefined) {
    if (patch.text !== null && (typeof patch.text !== "string" || patch.text.length > SLOT_TEXT_MAX_LENGTH)) {
      throw new ExtensionError("invalid-input", `slots.update patch: text must be a string of at most ${SLOT_TEXT_MAX_LENGTH} characters or null`);
    }
    parsed.text = patch.text;
  }
  if ("tooltip" in patch && patch.tooltip !== undefined) {
    if (
      patch.tooltip !== null &&
      (typeof patch.tooltip !== "string" || patch.tooltip.length > SLOT_TOOLTIP_MAX_LENGTH)
    ) {
      throw new ExtensionError("invalid-input", `slots.update patch: tooltip must be a string of at most ${SLOT_TOOLTIP_MAX_LENGTH} characters or null`);
    }
    parsed.tooltip = patch.tooltip;
  }
  if ("visible" in patch && patch.visible !== undefined) {
    if (patch.visible !== null && typeof patch.visible !== "boolean") {
      throw new ExtensionError("invalid-input", "slots.update patch: visible must be a boolean or null");
    }
    parsed.visible = patch.visible;
  }
  if ("badge" in patch && patch.badge !== undefined) {
    if (patch.badge !== null && !isValidBadge(patch.badge)) {
      throw new ExtensionError("invalid-input", `slots.update patch: badge must be an integer from 1 to ${SLOT_BADGE_MAX_COUNT}, "dot", or null`);
    }
    parsed.badge = patch.badge;
  }
  return parsed;
}

function applySlotPatch(current, patch) {
  const next = { ...(current ?? {}) };
  for (const field of SLOT_VALUE_FIELDS) {
    if (!(field in patch)) continue;
    const value = patch[field];
    if (value === null || value === undefined) delete next[field];
    else next[field] = value;
  }
  return Object.keys(next).length > 0 ? next : null;
}

function validateViewInput(input) {
  if (!isPlainObject(input)) {
    throw new ExtensionError("invalid-input", "view input must be an object");
  }
  if (input.kind !== "file") {
    throw new ExtensionError("invalid-input", "view input.kind must be \"file\"");
  }
  rejectUnknownKeys(input, ["kind", "path", "workspace"], "view input");
  if (typeof input.path !== "string" || input.path.length === 0 || input.path.length > 4096) {
    throw new ExtensionError("invalid-input", "view input.path must be a non-empty string of at most 4096 characters");
  }
  validateWorkspaceRef(input.workspace, "view input");
  return input;
}

// ---------------------------------------------------------------------------
// Capability table (mirrors vendor EXTENSION_CAPABILITIES)
// ---------------------------------------------------------------------------

// [id, kind, hasInput, requestIdentity]
const CAPABILITY_ROWS = [
  ["context.get", "call", true, false],
  ["context.onDidChange", "subscribe", false, false],
  ["models.onDidGenerate", "subscribe", false, false],
  ["models.list", "call", false, false],
  ["workbench.visibleSessions", "call", false, false],
  ["workbench.onDidChange", "subscribe", false, false],
  ["workbench.startDraft", "call", true, false],
  ["env.get", "call", false, false],
  ["env.onDidChange", "subscribe", false, false],
  ["settings.get", "call", false, false],
  ["settings.onDidChange", "subscribe", false, false],
  ["sessions.listProjects", "call", true, false],
  ["sessions.listSessions", "call", true, false],
  ["sessions.readSession", "call", true, false],
  ["sessions.waitSessions", "call", true, false],
  ["sessions.readRows", "call", true, false],
  ["sessions.onDidChangeList", "subscribe", false, false],
  ["sessions.onDidChangeConversation", "subscribe", true, false],
  ["sessions.onDidChangeRows", "subscribe", true, false],
  ["sessions.onDidChangeInteractions", "subscribe", true, false],
  ["sessions.resolveInteraction", "call", true, true],
  ["sessions.setPermissionMode", "call", true, true],
  ["sessions.createSession", "call", true, true],
  ["sessions.forkSession", "call", true, true],
  ["sessions.sendToSession", "call", true, true],
  ["sessions.interruptSession", "call", true, true],
  ["sessions.renameSession", "call", true, true],
  ["sessions.openSession", "call", true, false],
  ["sessions.setSessionArchived", "call", true, true],
  ["sessions.setSessionPinned", "call", true, true],
  ["settings.update", "call", true, false],
  ["grants.request", "call", false, false],
  ["notifications.show", "call", true, false],
  ["views.open", "call", true, false],
];

const CAPABILITIES = Object.fromEntries(
  CAPABILITY_ROWS.map(([id, kind, hasInput, requestIdentity]) => [
    id,
    { id, kind, hasInput, requestIdentity },
  ]),
);
const LOCALLY_WRAPPED_CAPABILITIES = new Set(["views.open"]);

function withRequestId(input) {
  if (!input || typeof input !== "object" || Array.isArray(input)) return input;
  if (input.requestId !== undefined) return input;
  return { ...input, requestId: randomUUID() };
}

// ---------------------------------------------------------------------------
// Capability client (supervisor-backed IExtensionWindowChannel)
// ---------------------------------------------------------------------------

const PENDING_SUBSCRIPTION_TTL_MS = 10_000;
const PENDING_SUBSCRIPTION_MAX_IDS = 64;
const PENDING_SUBSCRIPTION_MAX_MESSAGES_PER_ID = 64;

class CapabilityClient {
  constructor() {
    this.subscriptions = new Map();
    this.remoteBySubscriptionId = new Map();
    // Bounded buffer for `extension-window/subscriptionMessage` frames that
    // arrive before the `onDynamicSubscribe` response has been processed. The
    // supervisor may write the subscribe response and the first subscription
    // frames in the same stdin chunk, and both lines are read synchronously
    // before the response promise's `.then` microtask registers the id.
    this.pendingSubscriptionMessages = new Map();
    this.closed = false;
  }

  discardPendingSubscription(subscriptionId, reason, warn = true) {
    const pending = this.pendingSubscriptionMessages.get(subscriptionId);
    if (!pending) return;
    if (pending.timer) clearTimeout(pending.timer);
    this.pendingSubscriptionMessages.delete(subscriptionId);
    if (warn && pending.messages.length > 0) {
      hostLog(
        "warn",
        `dropped ${pending.messages.length} pending subscription message(s) for ${subscriptionId}: ${reason}`,
      );
    }
  }

  bufferPendingSubscriptionMessage(subscriptionId, params) {
    if (this.closed) return;
    let pending = this.pendingSubscriptionMessages.get(subscriptionId);
    if (!pending) {
      if (this.pendingSubscriptionMessages.size >= PENDING_SUBSCRIPTION_MAX_IDS) {
        const oldest = this.pendingSubscriptionMessages.keys().next().value;
        if (oldest !== undefined) {
          this.discardPendingSubscription(oldest, "pending subscription buffer is full");
        }
      }
      pending = { messages: [], timer: null };
      pending.timer = setTimeout(() => {
        this.discardPendingSubscription(subscriptionId, "pending subscription message expired");
      }, PENDING_SUBSCRIPTION_TTL_MS);
      pending.timer.unref?.();
      this.pendingSubscriptionMessages.set(subscriptionId, pending);
    }
    if (pending.messages.length >= PENDING_SUBSCRIPTION_MAX_MESSAGES_PER_ID) {
      hostLog(
        "warn",
        `dropped pending subscription message for ${subscriptionId}: per-subscription buffer is full`,
      );
      return;
    }
    pending.messages.push(params);
  }

  flushPendingSubscriptionMessages(subscriptionId) {
    const pending = this.pendingSubscriptionMessages.get(subscriptionId);
    if (!pending) return;
    if (pending.timer) clearTimeout(pending.timer);
    this.pendingSubscriptionMessages.delete(subscriptionId);
    for (const message of pending.messages) {
      if (this.closed) break;
      const entry = this.remoteBySubscriptionId.get(subscriptionId);
      if (!entry || entry.remote.disposed || entry.subscription.ended) break;
      this.handleSubscriptionMessage(message);
    }
  }

  validateInput(def, capabilityId, input) {
    if (def.hasInput) {
      if (input === undefined || input === null) {
        throw new ExtensionError("invalid-input", `${capabilityId}: input is required`);
      }
      if (typeof input !== "object") {
        throw new ExtensionError("invalid-input", `${capabilityId}: input must be an object`);
      }
    } else if (input !== undefined) {
      throw new ExtensionError("invalid-input", `${capabilityId}: takes no input`);
    }
  }

  async call(pluginId, capabilityId, input) {
    const def = CAPABILITIES[capabilityId];
    if (!def || def.kind !== "call") {
      throw new ExtensionError("not-declared", `unknown capability: ${capabilityId}`);
    }
    this.validateInput(def, capabilityId, input);
    const payload = { pluginId, capabilityId };
    if (input !== undefined) payload.input = input;
    try {
      return await sendRequest("extension-window/call", payload);
    } catch (error) {
      if (error instanceof ExtensionError) throw error;
      throw new ExtensionError("internal", `${capabilityId} failed`);
    }
  }

  subscribe(pluginId, capabilityId, input, listener, onError) {
    const def = CAPABILITIES[capabilityId];
    if (!def || def.kind !== "subscribe") {
      throw new ExtensionError("not-declared", `unknown capability: ${capabilityId}`);
    }
    this.validateInput(def, capabilityId, input);
    let key;
    try {
      key = JSON.stringify([pluginId, capabilityId, input ?? null]);
    } catch (error) {
      throw new ExtensionError("invalid-input", `${capabilityId}: input is not serializable: ${describe(error)}`);
    }
    let subscription = this.subscriptions.get(key);
    if (!subscription) {
      subscription = {
        key,
        pluginId,
        capabilityId,
        input,
        listeners: new Map(),
        remote: null,
        ended: false,
      };
      this.subscriptions.set(key, subscription);
    }
    subscription.listeners.set(listener, onError);
    if (!subscription.remote) this.openRemote(subscription);
    const current = subscription;
    return {
      dispose: () => {
        current.listeners.delete(listener);
        if (current.listeners.size > 0) return;
        current.remote?.dispose();
        current.remote = null;
        if (this.subscriptions.get(key) === current) this.subscriptions.delete(key);
      },
    };
  }

  openRemote(subscription) {
    if (this.closed || subscription.remote || subscription.ended) return;
    const remote = {
      subscriptionId: null,
      disposed: false,
      dispose: () => {
        if (remote.disposed) return;
        remote.disposed = true;
        const id = remote.subscriptionId;
        remote.subscriptionId = null;
        if (id) {
          this.remoteBySubscriptionId.delete(id);
          this.discardPendingSubscription(id, "subscription disposed");
          if (!this.closed) {
            sendRequest("extension-window/unsubscribe", { subscriptionId: id }).catch((error) => {
              hostLog(
                "warn",
                `unsubscribe ${subscription.capabilityId} failed: ${describe(error)}`,
                subscription.pluginId,
              );
            });
          }
        }
        if (subscription.remote === remote) subscription.remote = null;
      },
    };
    subscription.remote = remote;
    const payload = {
      pluginId: subscription.pluginId,
      capabilityId: subscription.capabilityId,
    };
    if (subscription.input !== undefined) payload.input = subscription.input;
    sendRequest("extension-window/onDynamicSubscribe", payload).then(
      (result) => {
        const id =
          isPlainObject(result) && typeof result.subscriptionId === "string"
            ? result.subscriptionId
            : null;
        if (remote.disposed || subscription.ended) {
          if (id) {
            this.discardPendingSubscription(id, "subscription disposed before registration", false);
            sendRequest("extension-window/unsubscribe", { subscriptionId: id }).catch(() => {});
          }
          return;
        }
        if (!id) {
          this.fail(
            subscription,
            remote,
            new ExtensionError("internal", `${subscription.capabilityId}: subscribe returned no subscriptionId`),
          );
          return;
        }
        remote.subscriptionId = id;
        this.remoteBySubscriptionId.set(id, { subscription, remote });
        this.flushPendingSubscriptionMessages(id);
      },
      (error) => {
        if (remote.disposed || subscription.ended) return;
        this.fail(
          subscription,
          remote,
          error instanceof ExtensionError
            ? error
            : new ExtensionError("internal", `${subscription.capabilityId} failed`),
        );
      },
    );
  }

  handleSubscriptionMessage(params) {
    if (!isPlainObject(params)) return;
    const { subscriptionId } = params;
    if (typeof subscriptionId !== "string" || !subscriptionId) return;
    const entry = this.remoteBySubscriptionId.get(subscriptionId);
    if (!entry) {
      // The subscribe response may still be in flight (see the pending buffer
      // above); keep the frame until `.then` registers the id or TTL expires.
      if (!this.closed) this.bufferPendingSubscriptionMessage(subscriptionId, params);
      return;
    }
    const { subscription, remote } = entry;
    if (remote.disposed || subscription.ended) return;
    if (params.kind === "error") {
      if (typeof params.code !== "string" || typeof params.message !== "string") {
        hostLog(
          "warn",
          `dropped an invalid ${subscription.capabilityId} event`,
          subscription.pluginId,
        );
        return;
      }
      this.fail(subscription, remote, new ExtensionError(params.code, params.message));
      return;
    }
    if (params.kind !== "event") {
      hostLog(
        "warn",
        `dropped an invalid ${subscription.capabilityId} event`,
        subscription.pluginId,
      );
      return;
    }
    const payload = params.event;
    for (const listener of [...subscription.listeners.keys()]) {
      try {
        runAsPlugin(subscription.pluginId, () => listener(payload));
      } catch (error) {
        hostLog(
          "error",
          `listener of ${subscription.capabilityId} threw: ${describe(error)}`,
          subscription.pluginId,
        );
      }
    }
  }

  fail(subscription, remote, error) {
    remote.dispose();
    subscription.remote = null;
    subscription.ended = true;
    if (this.subscriptions.get(subscription.key) === subscription) {
      this.subscriptions.delete(subscription.key);
    }
    const listeners = [...subscription.listeners.values()];
    subscription.listeners.clear();
    if (listeners.every((onError) => !onError)) {
      hostLog(
        "warn",
        `subscription ${subscription.capabilityId} ended: ${error.code} ${error.message}`,
        subscription.pluginId,
      );
      return;
    }
    for (const onError of listeners) {
      if (!onError) continue;
      try {
        runAsPlugin(subscription.pluginId, () => onError(error));
      } catch (thrown) {
        hostLog(
          "error",
          `onError of ${subscription.capabilityId} threw: ${describe(thrown)}`,
          subscription.pluginId,
        );
      }
    }
  }

  dispose() {
    this.closed = true;
    for (const subscription of this.subscriptions.values()) {
      subscription.remote && (subscription.remote.disposed = true);
      subscription.listeners.clear();
    }
    this.subscriptions.clear();
    this.remoteBySubscriptionId.clear();
    for (const pending of this.pendingSubscriptionMessages.values()) {
      if (pending.timer) clearTimeout(pending.timer);
    }
    this.pendingSubscriptionMessages.clear();
  }
}

// ---------------------------------------------------------------------------
// ExtensionContext (frozen per-plugin API surface)
// ---------------------------------------------------------------------------

function createExtensionContext(backend, capabilities) {
  let disposed = false;
  const owned = new Set();
  const assertLive = (what) => {
    if (disposed) throw new ExtensionError("disposed", `${what}: extension is deactivated`);
  };
  const own = (dispose) => {
    let done = false;
    const disposable = {
      dispose() {
        if (done) return;
        done = true;
        owned.delete(disposable);
        dispose();
      },
    };
    owned.add(disposable);
    return disposable;
  };
  const log = (level) => (...args) => {
    hostLog(level, formatLogArgs(args), backend.pluginId);
  };

  const namespaces = {};
  for (const [capabilityId, def] of Object.entries(CAPABILITIES)) {
    if (LOCALLY_WRAPPED_CAPABILITIES.has(capabilityId)) continue;
    const dot = capabilityId.indexOf(".");
    const namespace = capabilityId.slice(0, dot);
    const name = capabilityId.slice(dot + 1);
    const target = (namespaces[namespace] ??= {});
    target[name] =
      def.kind === "call"
        ? (input) => {
            assertLive(capabilityId);
            return capabilities.call(
              backend.pluginId,
              capabilityId,
              def.requestIdentity ? withRequestId(input) : input,
            );
          }
        : (...args) => {
            assertLive(capabilityId);
            const withInput = typeof args[0] !== "function";
            const input = withInput ? args[0] : undefined;
            const listener = args[withInput ? 1 : 0];
            const onError = args[withInput ? 2 : 1];
            if (typeof listener !== "function") {
              throw new ExtensionError("invalid-input", `${capabilityId} expects a listener`);
            }
            if (onError !== undefined && typeof onError !== "function") {
              throw new ExtensionError("invalid-input", `${capabilityId} onError must be a function`);
            }
            const subscription = capabilities.subscribe(
              backend.pluginId,
              capabilityId,
              input,
              listener,
              onError,
            );
            return own(() => subscription.dispose());
          };
  }

  const ctx = {
    extension: {
      id: backend.pluginId,
      version: backend.version,
      path: backend.rootPath,
      dataPath: backend.dataPath,
    },
    log: { info: log("info"), warn: log("warn"), error: log("error") },
    commands: {
      register(id, run) {
        assertLive("commands.register");
        if (!backend.isCommandDeclared(id)) {
          throw new ExtensionError("not-declared", `command is not declared in the manifest: ${id}`);
        }
        if (typeof run !== "function") {
          throw new ExtensionError("invalid-input", "commands.register expects a function");
        }
        return own(backend.registerCommand(id, run));
      },
    },
    slots: {
      update(itemId, patch, scope) {
        assertLive("slots.update");
        if (!backend.isSlotItemDeclared(itemId)) {
          throw new ExtensionError(
            "not-declared",
            `slot item is not declared in the manifest: ${itemId}`,
          );
        }
        const parsedPatch = validateSlotPatch(patch);
        validateScopeInput(scope, "slots.update scope");
        backend.updateSlot(itemId, parsedPatch, slotScopeKey(scope));
      },
    },
    views: {
      register(id, view) {
        assertLive("views.register");
        if (!backend.isViewDeclared(id)) {
          throw new ExtensionError("not-declared", `view is not declared in the manifest: ${id}`);
        }
        const helperForm =
          view &&
          typeof view === "object" &&
          typeof view.entry === "string" &&
          ["undefined", "function"].includes(typeof view.onDidOpen);
        if (typeof view !== "function" && !helperForm) {
          throw new ExtensionError(
            "invalid-input",
            "views.register expects a ViewDefinition with entry (and an optional onDidOpen function) or a server factory",
          );
        }
        return own(backend.registerView(id, view));
      },
      open(id, scope) {
        assertLive("views.open");
        if (!backend.isViewDeclared(id)) {
          return Promise.reject(
            new ExtensionError("not-declared", `view is not declared in the manifest: ${id}`),
          );
        }
        if (scope !== undefined) validateScopeInput(scope, "views.open scope");
        return capabilities
          .call(backend.pluginId, "views.open", { viewId: id, ...(scope !== undefined ? { scope } : {}) })
          .then(() => undefined);
      },
    },
    ...namespaces,
  };

  return {
    ctx: deepFreeze(ctx),
    get disposed() {
      return disposed;
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      for (const disposable of [...owned]) disposable.dispose();
      owned.clear();
    },
  };
}

// ---------------------------------------------------------------------------
// View host (helper ViewDefinition only; no MCP SDK dependency)
// ---------------------------------------------------------------------------

async function readViewEntry(rootPath, entry) {
  const target = path.resolve(rootPath, entry);
  const lexical = path.relative(rootPath, target);
  if (!lexical || lexical.startsWith("..") || path.isAbsolute(lexical)) {
    throw new Error(`view entry must be a file inside the plugin root: ${entry}`);
  }
  const [realRoot, realTarget] = await Promise.all([
    fsp.realpath(rootPath),
    fsp.realpath(target),
  ]);
  const real = path.relative(realRoot, realTarget);
  if (!real || real.startsWith("..") || path.isAbsolute(real)) {
    throw new Error(`view entry resolves outside the plugin root: ${entry}`);
  }
  return fsp.readFile(realTarget, "utf8");
}

function uriOf(params) {
  const uri = params?.uri;
  if (typeof uri !== "string" || !uri) {
    throw new ExtensionError("invalid-input", "uri is required");
  }
  return uri;
}

function toCallToolResult(value) {
  if (isPlainObject(value) && Array.isArray(value.content)) return value;
  const text = typeof value === "string" ? value : (JSON.stringify(value) ?? "null");
  return {
    content: [{ type: "text", text }],
    ...(isPlainObject(value) ? { structuredContent: value } : {}),
  };
}

function validateViewDefinition(definition) {
  const tools = definition.tools ?? {};
  const resources = definition.resources ?? {};
  if (!isPlainObject(tools)) throw new Error("view tools must be an object");
  if (!isPlainObject(resources)) throw new Error("view resources must be an object");
  for (const [name, tool] of Object.entries(tools)) {
    if (!isPlainObject(tool) || typeof tool.run !== "function") {
      throw new Error(`view tool ${name} must have a run function`);
    }
    if (tool.description !== undefined && typeof tool.description !== "string") {
      throw new Error(`view tool ${name} description must be a string`);
    }
    if (tool.inputSchema !== undefined && !isPlainObject(tool.inputSchema)) {
      throw new Error(`view tool ${name} inputSchema must be an object`);
    }
  }
  for (const [uri, resource] of Object.entries(resources)) {
    if (!isPlainObject(resource) || typeof resource.read !== "function") {
      throw new Error(`view resource ${uri} must have a read function`);
    }
    if (resource.mimeType !== undefined && typeof resource.mimeType !== "string") {
      throw new Error(`view resource ${uri} mimeType must be a string`);
    }
  }
  return { tools, resources };
}

class ViewHost {
  constructor() {
    this.instances = new Map();
  }

  onNotification(notification) {
    sendNotification("onDynamicViewNotifications", notification);
  }

  async open(params) {
    const { instanceId, pluginId, viewId, rootPath, scope, input, view } = params;
    if (this.instances.has(instanceId)) {
      throw new ExtensionError("invalid-input", `view instance already open: ${instanceId}`);
    }
    if (typeof view === "function") {
      throw new ExtensionError(
        "unavailable",
        "ViewServerFactory (custom MCP server) is not supported by this standalone extension host; register a ViewDefinition instead",
      );
    }
    const pageUri = `ui://${pluginId}/${viewId}`;
    const closeListeners = new Set();
    let record = null;
    const instance = Object.freeze({
      id: instanceId,
      viewId,
      scope,
      ...(scope.kind === "session" ? { sessionId: scope.sessionId } : {}),
      ...(input ? { input: Object.freeze({ ...input }) } : {}),
      notify: (uri) => {
        if (record) this.notifySubscribed(record, uri);
      },
      onDidClose: (listener) => {
        closeListeners.add(listener);
        return { dispose: () => closeListeners.delete(listener) };
      },
    });
    record = {
      instanceId,
      pluginId,
      viewId,
      rootPath,
      scope,
      input,
      instance,
      pageUri,
      definition: view,
      subscriptions: new Set(),
      closeListeners,
      closed: false,
    };
    this.instances.set(instanceId, record);
    try {
      const { tools, resources } = validateViewDefinition(view);
      record.tools = tools;
      record.resources = resources;
      if (view.onDidOpen) {
        await runAsPlugin(pluginId, () => view.onDidOpen(instance));
      }
      const text = await readViewEntry(rootPath, view.entry);
      hostLog(
        "info",
        `view opened ${viewId} instance=${instanceId}${input ? ` input=${input.kind}` : ""}`,
        pluginId,
      );
      return {
        contents: [{ uri: pageUri, mimeType: MCP_APPS_RESOURCE_MIME_TYPE, text }],
      };
    } catch (error) {
      await this.close(instanceId);
      hostLog("error", `open view ${viewId} failed: ${describe(error)}`, pluginId);
      throw new ExtensionError("internal", `open view failed: ${describe(error)}`);
    }
  }

  async request(input) {
    const record = this.instances.get(input.instanceId);
    if (!record || record.closed) {
      throw new ExtensionError("invalid-input", `view instance is not open: ${input.instanceId}`);
    }
    const params = input.params;
    switch (input.method) {
      case "tools/list":
        return {
          tools: Object.entries(record.tools).map(([name, tool]) => ({
            name,
            ...(tool.description ? { description: tool.description } : {}),
            inputSchema: tool.inputSchema ?? { type: "object", properties: {} },
          })),
        };
      case "tools/call": {
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "tools/call params are required");
        }
        const name = params.name;
        const tool = Object.hasOwn(record.tools, name) ? record.tools[name] : undefined;
        if (!tool) {
          throw new ExtensionError("invalid-input", `unknown view tool: ${name}`);
        }
        const args = params.arguments ?? {};
        if (!isPlainObject(args)) {
          throw new ExtensionError("invalid-input", "tools/call arguments must be an object");
        }
        try {
          const value = await runAsPlugin(record.pluginId, () =>
            tool.run(args, { view: record.instance }),
          );
          return toCallToolResult(value);
        } catch (error) {
          return { isError: true, content: [{ type: "text", text: describe(error) }] };
        }
      }
      case "resources/list":
        return {
          resources: [
            { uri: record.pageUri, name: record.pageUri, mimeType: MCP_APPS_RESOURCE_MIME_TYPE },
            ...Object.entries(record.resources).map(([uri, resource]) => ({
              uri,
              name: uri,
              mimeType: resource.mimeType ?? DEFAULT_RESOURCE_MIME_TYPE,
            })),
          ],
        };
      case "resources/templates/list":
        return { resourceTemplates: [] };
      case "resources/read": {
        const uri = uriOf(params);
        if (uri === record.pageUri) {
          const text = await readViewEntry(record.rootPath, record.definition.entry);
          return { contents: [{ uri, mimeType: MCP_APPS_RESOURCE_MIME_TYPE, text }] };
        }
        const resource = Object.hasOwn(record.resources, uri) ? record.resources[uri] : undefined;
        if (!resource) {
          throw new ExtensionError("invalid-input", `unknown view resource: ${uri}`);
        }
        const text = await runAsPlugin(record.pluginId, () =>
          resource.read({ view: record.instance }),
        );
        if (typeof text !== "string") {
          throw new ExtensionError("invalid-input", `view resource must return a string: ${uri}`);
        }
        return {
          contents: [{ uri, mimeType: resource.mimeType ?? DEFAULT_RESOURCE_MIME_TYPE, text }],
        };
      }
      case "resources/subscribe": {
        const uri = uriOf(params);
        record.subscriptions.add(uri);
        return {};
      }
      case "resources/unsubscribe": {
        const uri = uriOf(params);
        record.subscriptions.delete(uri);
        return {};
      }
      default:
        throw new ExtensionError("invalid-input", `unsupported view request method: ${input.method}`);
    }
  }

  async close(instanceId) {
    const record = this.instances.get(instanceId);
    if (!record || record.closed) return;
    record.closed = true;
    this.instances.delete(instanceId);
    for (const listener of [...record.closeListeners]) {
      try {
        runAsPlugin(record.pluginId, listener);
      } catch (error) {
        hostLog("error", `view onDidClose listener threw: ${describe(error)}`, record.pluginId);
      }
    }
    record.closeListeners.clear();
    hostLog(
      "info",
      `view closed ${record.viewId} instance=${instanceId}`,
      record.pluginId,
    );
  }

  async closePlugin(pluginId) {
    const ids = [...this.instances.values()]
      .filter((record) => record.pluginId === pluginId)
      .map((record) => record.instanceId);
    await Promise.all(ids.map((id) => this.close(id)));
  }

  async closeAll() {
    await Promise.all([...this.instances.keys()].map((id) => this.close(id)));
  }

  notifySubscribed(record, uri) {
    if (record.closed || !record.subscriptions.has(uri)) return;
    this.onNotification({
      instanceId: record.instanceId,
      method: "notifications/resources/updated",
      params: { uri },
    });
  }
}

// ---------------------------------------------------------------------------
// Extension registry (contributions owner + activation transaction)
// ---------------------------------------------------------------------------

function declarationKey(decl) {
  return JSON.stringify(decl);
}

function withTimeout(promise, ms, message) {
  return new Promise((resolvePromise, reject) => {
    const timer = setTimeout(() => reject(new Error(message)), ms);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolvePromise(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

async function ensureDataPath(dataPath) {
  if (!dataPath) throw new Error(ACTIVATION_HOLD_MESSAGE);
  try {
    await fsp.mkdir(dataPath, { recursive: true });
  } catch (error) {
    const code = error && typeof error === "object" ? error.code : undefined;
    throw new Error(`could not create the plugin data directory (${code ?? "error"})`);
  }
}

function isValidDeclaration(decl) {
  if (!isPlainObject(decl)) return false;
  if (typeof decl.pluginId !== "string" || !decl.pluginId) return false;
  if (typeof decl.rootPath !== "string" || !decl.rootPath) return false;
  if (decl.version !== undefined && typeof decl.version !== "string") return false;
  if (decl.dataPath !== undefined && typeof decl.dataPath !== "string") return false;
  if (decl.main !== undefined && (typeof decl.main !== "string" || !decl.main)) return false;
  for (const field of ["activationEvents", "commands", "views", "slotItems"]) {
    if (!Array.isArray(decl[field]) || !decl[field].every((item) => typeof item === "string")) {
      return false;
    }
  }
  if (!decl.commands.every(isLocalId) || !decl.views.every(isLocalId) || !decl.slotItems.every(isLocalId)) {
    return false;
  }
  return true;
}

class ExtensionRegistry {
  constructor(gen, capabilities, views, requestRestart) {
    this.gen = gen;
    this.capabilities = capabilities;
    this.views = views;
    this.requestRestart = requestRestart;
    this.records = new Map();
    this.failedReasons = new Map();
    this.values = new Map();
    this.listeners = new Set();
    this.rev = 0;
    this.inventoryChain = Promise.resolve();
    this.restartRequested = false;
  }

  onMessage(listener) {
    this.listeners.add(listener);
    return { dispose: () => this.listeners.delete(listener) };
  }

  snapshot() {
    const values = {};
    for (const [itemId, byScope] of this.values) {
      values[itemId] = Object.fromEntries(byScope);
    }
    return {
      kind: "snapshot",
      gen: this.gen,
      rev: this.rev,
      extensions: [...this.records.values()].map((record) => ({
        pluginId: record.decl.pluginId,
        state: record.state,
        ...(record.reason ? { reason: record.reason } : {}),
      })),
      values,
    };
  }

  setDeclarations(declarations) {
    const run = this.inventoryChain.then(() => this.applyDeclarations(declarations));
    this.inventoryChain = run.catch(() => {});
    return run;
  }

  async executeCommand(input) {
    const { record, localId } = this.findByGlobalId(input.commandId);
    if (!record?.decl.commands.includes(localId)) {
      throw new ExtensionError("not-declared", `command is not declared: ${input.commandId}`);
    }
    await this.ensureActive(record, `onCommand:${localId}`);
    const run = record.commands.get(localId);
    if (!run) {
      throw new ExtensionError("internal", `command is declared but not registered: ${input.commandId}`);
    }
    const pluginId = record.decl.pluginId;
    if (!input.args) {
      hostLog("info", `run command ${input.commandId} scope=${input.scope.kind}`, pluginId);
    }
    let result;
    try {
      result = await runAsPlugin(pluginId, () =>
        run({ scope: input.scope, ...(input.args ? { args: input.args } : {}) }),
      );
    } catch (error) {
      hostLog("error", `command ${input.commandId} failed: ${describe(error)}`, pluginId);
      throw new ExtensionError("internal", `command failed: ${input.commandId}`);
    }
    if (result === undefined) return undefined;
    try {
      return JSON.parse(JSON.stringify(result));
    } catch (error) {
      hostLog(
        "warn",
        `command ${input.commandId} returned a value that is not JSON: ${describe(error)}`,
        pluginId,
      );
      return undefined;
    }
  }

  async openView(input) {
    const { record, localId } = this.findByGlobalId(input.viewId);
    if (!record?.decl.views.includes(localId)) {
      throw new ExtensionError("not-declared", `view is not declared: ${input.viewId}`);
    }
    await this.ensureActive(record, `onView:${localId}`);
    const view = record.views.get(localId);
    if (!view) {
      throw new ExtensionError("internal", `view is declared but not registered: ${input.viewId}`);
    }
    return this.views.open({
      instanceId: input.instanceId,
      pluginId: record.decl.pluginId,
      viewId: localId,
      rootPath: record.decl.rootPath,
      scope: input.scope,
      ...(input.input ? { input: input.input } : {}),
      view,
    });
  }

  async deactivateAll(budgetMs) {
    const records = [...this.records.values()];
    await Promise.race([
      Promise.allSettled(records.map((record) => this.deactivate(record, "host dispose"))),
      new Promise((resolveTimer) => setTimeout(resolveTimer, budgetMs)),
    ]);
  }

  findByGlobalId(globalId) {
    const record = [...this.records.values()].find((item) =>
      globalId.startsWith(`${item.decl.pluginId}/`),
    );
    return {
      record,
      localId: record ? globalId.slice(record.decl.pluginId.length + 1) : "",
    };
  }

  async ensureActive(record, event) {
    if (record.state === "resolved") await this.activate(record, event);
    else if (record.activation) await record.activation;
    if (record.state !== "active") {
      throw new ExtensionError("internal", `extension ${record.decl.pluginId} is ${record.state}`);
    }
  }

  async applyDeclarations(declarations) {
    if (!isPlainObject(declarations) || !Array.isArray(declarations.plugins)) {
      throw new ExtensionError("invalid-input", "declarations.plugins must be an array");
    }
    for (const decl of declarations.plugins) {
      if (!isValidDeclaration(decl)) {
        throw new ExtensionError("invalid-input", "invalid extension declaration");
      }
    }
    let changed = false;
    const seen = new Set();
    const toActivate = [];
    for (const decl of declarations.plugins) {
      const { pluginId } = decl;
      if (seen.has(pluginId)) {
        throw new ExtensionError("invalid-input", `duplicate pluginId: ${pluginId}`);
      }
      seen.add(pluginId);
      const declKey = declarationKey(decl);
      const existing = this.records.get(pluginId);
      if (existing && existing.declKey === declKey) {
        existing.decl = decl;
        continue;
      }
      if (existing && existing.module) {
        if (!this.restartRequested) {
          this.restartRequested = true;
          hostLog(
            "info",
            "declaration of an activated extension changed; requesting planned restart",
            pluginId,
          );
          this.requestRestart(`manifest changed: ${pluginId}`);
        }
        continue;
      }
      if (existing) await this.remove(existing, "manifest changed");
      const record = this.createRecord(decl, declKey);
      this.records.set(pluginId, record);
      registerPluginRoot(decl.rootPath, pluginId);
      changed = true;
      hostLog(
        record.state === "resolved" ? "info" : "warn",
        `extension ${record.state}${record.reason ? `: ${record.reason}` : ""}`,
        pluginId,
      );
      if (record.state === "resolved" && record.activationEvents.has("onAvailable")) {
        toActivate.push(record);
      }
    }
    for (const record of [...this.records.values()]) {
      if (seen.has(record.decl.pluginId)) continue;
      await this.remove(record, "plugin disabled, removed or no longer a valid extension");
      changed = true;
    }
    if (changed) this.pushSnapshot("declarations");
    for (const record of toActivate) {
      void this.activate(record, "onAvailable").catch(() => {});
    }
  }

  createRecord(decl, declKey) {
    const failedReason = this.failedReasons.get(decl.pluginId);
    return {
      decl,
      declKey,
      activationEvents: new Set(decl.activationEvents),
      state: failedReason ? "failed" : "resolved",
      ...(failedReason ? { reason: failedReason } : {}),
      activation: null,
      context: null,
      module: null,
      commands: new Map(),
      views: new Map(),
      itemIds: new Set(decl.slotItems.map((id) => extensionGlobalId(decl.pluginId, id))),
    };
  }

  activate(record, event) {
    if (record.activation) return record.activation;
    if (record.state !== "resolved") return Promise.resolve();
    const main = record.decl.main;
    if (!main) return Promise.resolve();
    const activation = this.runActivation(record, main, event);
    record.activation = activation;
    return activation;
  }

  async runActivation(record, main, event) {
    const { pluginId, rootPath } = record.decl;
    record.state = "activating";
    this.pushSnapshot(`activating ${pluginId}`);
    hostLog("info", `activating (${event})`, pluginId);
    const startedAt = Date.now();
    const tx = { commands: new Map(), views: new Map(), values: new Map() };
    const handle = createExtensionContext(
      {
        pluginId,
        version: record.decl.version ?? "0.0.0",
        rootPath,
        dataPath: record.decl.dataPath ?? "",
        isCommandDeclared: (id) => record.decl.commands.includes(id),
        isSlotItemDeclared: (id) => record.decl.slotItems.includes(id),
        isViewDeclared: (id) => record.decl.views.includes(id),
        registerView: (id, view) => {
          const target = record.state === "active" ? record.views : tx.views;
          target.set(id, view);
          return () => {
            if (record.views.get(id) === view) record.views.delete(id);
            if (tx.views.get(id) === view) tx.views.delete(id);
          };
        },
        registerCommand: (id, run) => {
          const target = record.state === "active" ? record.commands : tx.commands;
          target.set(id, run);
          return () => {
            if (record.commands.get(id) === run) record.commands.delete(id);
            if (tx.commands.get(id) === run) tx.commands.delete(id);
          };
        },
        updateSlot: (id, patch, scopeKey) => {
          const itemId = extensionGlobalId(pluginId, id);
          if (record.state === "active") {
            this.updateValue(itemId, patch, scopeKey);
          } else {
            const byScope = tx.values.get(itemId) ?? new Map();
            const current = byScope.has(scopeKey)
              ? (byScope.get(scopeKey) ?? undefined)
              : this.values.get(itemId)?.get(scopeKey);
            byScope.set(scopeKey, applySlotPatch(current, patch));
            tx.values.set(itemId, byScope);
          }
        },
      },
      this.capabilities,
    );
    record.context = handle;
    try {
      await ensureDataPath(record.decl.dataPath);
      const entry = path.resolve(rootPath, main);
      const rel = path.relative(rootPath, entry);
      if (rel.startsWith("..") || path.isAbsolute(rel)) {
        throw new Error("main resolves outside the plugin root");
      }
      const loaded = await runAsPlugin(pluginId, () => import(pathToFileURL(entry).href));
      const module =
        typeof loaded.activate === "function" ? loaded : loaded.default;
      if (!module || typeof module.activate !== "function") {
        throw new Error("entry does not export activate()");
      }
      record.module = module;
      await withTimeout(
        Promise.resolve(runAsPlugin(pluginId, () => module.activate(handle.ctx))),
        ACTIVATION_TIMEOUT_MS,
        `activate() did not finish within ${ACTIVATION_TIMEOUT_MS / 1000}s`,
      );
      if (record.context !== handle) return;
      for (const [id, run] of tx.commands) record.commands.set(id, run);
      for (const [id, view] of tx.views) record.views.set(id, view);
      for (const [itemId, byScope] of tx.values) {
        for (const [scopeKey, value] of byScope) this.setValue(itemId, scopeKey, value);
      }
      record.state = "active";
      record.activation = null;
      hostLog("info", `activated in ${Date.now() - startedAt}ms`, pluginId);
      this.pushSnapshot(`activated ${pluginId}`);
    } catch (error) {
      handle.dispose();
      if (record.context !== handle) return;
      record.context = null;
      record.commands.clear();
      record.views.clear();
      record.state = "failed";
      record.reason = describe(error);
      record.activation = null;
      this.failedReasons.set(pluginId, record.reason);
      this.clearValues(record);
      hostLog("error", `activation failed: ${record.reason}`, pluginId);
      this.pushSnapshot(`failed ${pluginId}`);
    }
  }

  async deactivate(record, reason) {
    const handle = record.context;
    record.context = null;
    const module = record.module;
    if (module?.deactivate && record.state === "active") {
      try {
        await runAsPlugin(record.decl.pluginId, () => module.deactivate());
      } catch (error) {
        hostLog("warn", `deactivate failed: ${describe(error)}`, record.decl.pluginId);
      }
    }
    handle?.dispose();
    record.commands.clear();
    record.views.clear();
    await this.views.closePlugin(record.decl.pluginId);
    this.clearValues(record);
    if (handle) hostLog("info", `deactivated (${reason})`, record.decl.pluginId);
  }

  async remove(record, reason) {
    this.records.delete(record.decl.pluginId);
    unregisterPluginRoot(record.decl.rootPath);
    await this.deactivate(record, reason);
  }

  clearValues(record) {
    for (const itemId of record.itemIds) this.values.delete(itemId);
  }

  setValue(itemId, scopeKey, value) {
    const byScope = this.values.get(itemId) ?? new Map();
    if (value) byScope.set(scopeKey, value);
    else byScope.delete(scopeKey);
    if (byScope.size > 0) this.values.set(itemId, byScope);
    else this.values.delete(itemId);
  }

  updateValue(itemId, patch, scopeKey) {
    const value = applySlotPatch(this.values.get(itemId)?.get(scopeKey), patch);
    this.setValue(itemId, scopeKey, value);
    this.rev += 1;
    this.emit({
      kind: "delta",
      gen: this.gen,
      rev: this.rev,
      itemId,
      scopeKey,
      value,
    });
  }

  pushSnapshot(reason) {
    this.rev += 1;
    const snapshot = this.snapshot();
    hostLog(
      "info",
      `contributions snapshot gen=${snapshot.gen} rev=${snapshot.rev} extensions=${snapshot.extensions.length} (${reason})`,
    );
    this.emit(snapshot);
  }

  emit(message) {
    for (const listener of [...this.listeners]) listener(message);
  }
}

// ---------------------------------------------------------------------------
// Host wiring
// ---------------------------------------------------------------------------

let generation = null;
let registry = null;
let exitStarted = false;
const capabilities = new CapabilityClient();
const views = new ViewHost();

function requireRegistry() {
  if (!registry) {
    throw new ExtensionError("host-unavailable", "extension host is not initialized");
  }
  return registry;
}

function handleHostNotification(method, params) {
  if (method === "extension-window/subscriptionMessage") {
    capabilities.handleSubscriptionMessage(params);
    return;
  }
  hostLog("warn", `ignored unknown host notification: ${method}`);
}

async function handleHostRequest(id, method, params) {
  try {
    switch (method) {
      case "extension-host/init": {
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "init params must be an object");
        }
        rejectUnknownKeys(params, ["gen"], "init params");
        if (!Number.isInteger(params.gen) || params.gen <= 0) {
          throw new ExtensionError("invalid-input", "init params.gen must be a positive integer");
        }
        if (generation !== null) {
          throw new ExtensionError("invalid-input", "extension host is already initialized");
        }
        generation = params.gen;
        registry = new ExtensionRegistry(
          generation,
          capabilities,
          views,
          (reason) => {
            sendNotification("extension-host/request-restart", { reason });
          },
        );
        registry.onMessage((message) => {
          sendNotification("onDynamicContributions", message);
        });
        await enableEnvironmentProxy();
        hostLog("info", `extension host initialized gen=${generation}`);
        respondResult(id, { gen: generation });
        return;
      }
      case "extension-host/probe": {
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "probe params must be an object");
        }
        rejectUnknownKeys(params, ["seq"], "probe params");
        if (!Number.isInteger(params.seq)) {
          throw new ExtensionError("invalid-input", "probe params.seq must be an integer");
        }
        respondResult(id, { seq: params.seq });
        return;
      }
      case "extension-host/dispose": {
        if (params !== null && params !== undefined) {
          if (!isPlainObject(params)) {
            throw new ExtensionError("invalid-input", "dispose params must be an object");
          }
          rejectUnknownKeys(params, [], "dispose params");
        }
        respondResult(id, { ok: true });
        setImmediate(() => {
          void beginDispose(true);
        });
        return;
      }
      case "setDeclarations": {
        const active = requireRegistry();
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "setDeclarations params must be an object");
        }
        rejectUnknownKeys(params, ["plugins"], "setDeclarations params");
        await active.setDeclarations(params);
        respondResult(id, null);
        return;
      }
      case "executeCommand": {
        const active = requireRegistry();
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "executeCommand params must be an object");
        }
        rejectUnknownKeys(params, ["commandId", "scope", "args"], "executeCommand params");
        if (typeof params.commandId !== "string" || !params.commandId) {
          throw new ExtensionError("invalid-input", "executeCommand params.commandId must be a non-empty string");
        }
        validateResolvedScope(params.scope, "executeCommand params.scope");
        if (params.args !== undefined && !isPlainObject(params.args)) {
          throw new ExtensionError("invalid-input", "executeCommand params.args must be an object");
        }
        const result = await active.executeCommand(params);
        respondResult(id, result === undefined ? null : result);
        return;
      }
      case "openView": {
        const active = requireRegistry();
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "openView params must be an object");
        }
        rejectUnknownKeys(params, ["instanceId", "viewId", "scope", "input"], "openView params");
        if (
          typeof params.instanceId !== "string" ||
          params.instanceId.length === 0 ||
          params.instanceId.length > 128
        ) {
          throw new ExtensionError("invalid-input", "openView params.instanceId must be a non-empty string of at most 128 characters");
        }
        if (typeof params.viewId !== "string" || !params.viewId) {
          throw new ExtensionError("invalid-input", "openView params.viewId must be a non-empty string");
        }
        validateResolvedScope(params.scope, "openView params.scope");
        if (params.input !== undefined) validateViewInput(params.input);
        const result = await active.openView(params);
        respondResult(id, result);
        return;
      }
      case "viewRequest": {
        requireRegistry();
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "viewRequest params must be an object");
        }
        rejectUnknownKeys(params, ["instanceId", "method", "params"], "viewRequest params");
        if (
          typeof params.instanceId !== "string" ||
          params.instanceId.length === 0 ||
          params.instanceId.length > 128
        ) {
          throw new ExtensionError("invalid-input", "viewRequest params.instanceId must be a non-empty string of at most 128 characters");
        }
        if (typeof params.method !== "string" || !EXTENSION_VIEW_REQUEST_METHODS.has(params.method)) {
          throw new ExtensionError("invalid-input", `viewRequest method is not allowed: ${String(params.method)}`);
        }
        if (params.params !== undefined && !isPlainObject(params.params)) {
          throw new ExtensionError("invalid-input", "viewRequest params.params must be an object");
        }
        const result = await views.request(params);
        respondResult(id, result === undefined ? null : result);
        return;
      }
      case "closeView": {
        requireRegistry();
        if (!isPlainObject(params)) {
          throw new ExtensionError("invalid-input", "closeView params must be an object");
        }
        rejectUnknownKeys(params, ["instanceId"], "closeView params");
        if (
          typeof params.instanceId !== "string" ||
          params.instanceId.length === 0 ||
          params.instanceId.length > 128
        ) {
          throw new ExtensionError("invalid-input", "closeView params.instanceId must be a non-empty string of at most 128 characters");
        }
        await views.close(params.instanceId);
        respondResult(id, null);
        return;
      }
      default:
        throw new ExtensionError("invalid-input", `unknown method: ${method}`);
    }
  } catch (error) {
    respondError(id, error);
  }
}

function handleLine(line) {
  const trimmed = line.trim();
  if (!trimmed) return;
  let message;
  try {
    message = JSON.parse(trimmed);
  } catch (error) {
    hostLog("warn", `dropped malformed protocol line: ${describe(error)}`);
    return;
  }
  if (!isPlainObject(message) || message.jsonrpc !== "2.0") {
    hostLog("warn", "dropped protocol message with invalid envelope");
    return;
  }
  if (typeof message.method === "string") {
    if (message.id !== undefined) {
      void handleHostRequest(message.id, message.method, message.params ?? null);
    } else {
      handleHostNotification(message.method, message.params ?? null);
    }
    return;
  }
  if (message.id !== undefined) {
    handleResponse(message);
  }
}

async function beginDispose(fromRpc) {
  if (exitStarted) return;
  exitStarted = true;
  try {
    if (registry) {
      await registry.deactivateAll(DEACTIVATE_BUDGET_MS);
    }
    await views.closeAll();
  } catch (error) {
    hostLog("warn", `dispose cleanup failed: ${describe(error)}`);
  }
  capabilities.dispose();
  if (!fromRpc) hostLog("info", "extension host disposed");
  await new Promise((resolveTimer) => setImmediate(resolveTimer));
  exitHost(0);
}

function main() {
  installRuntimeGuards();
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  let closed = false;
  input.on("line", handleLine);
  input.on("close", () => {
    if (closed) return;
    closed = true;
    if (!exitStarted) {
      hostLog("info", "stdin closed; disposing extension host");
      void beginDispose(false);
    }
  });
  hostLog("info", `extension host bootstrap ready pid=${process.pid} node=${process.version}`);
}

main();
