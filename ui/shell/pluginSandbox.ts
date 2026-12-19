import type {
  McpAppInstance,
  McpAppsResourcePermission,
  PluginSandboxHandle,
  PluginSandboxPlatformPort,
  PluginSandboxPortsEvent,
  PluginSandboxResourceMeta,
} from "@witcode/shared/mcp-apps";
import {
  HubPeerClient,
  HubPeerError,
  unsupportedHubMethod,
  type HubPeerConnectionLost,
  type HubPeerStatus,
} from "./hubPeer.js";
import type { TauriPlatformInvoke, TauriPlatformListen } from "./tauriPlatform.js";
import { GEN_UI_SANDBOX_ASSETS } from "./gen-ui/assets.js";
import { GenUiInjectionError, injectGenUiSandboxHtml } from "./gen-ui/inject.js";

/**
 * Desktop plugin-ui peer + sandbox host for `IPlatformService.pluginSandbox`.
 *
 * Responsibilities:
 * - answer host requests that only the desktop UI can serve
 *   (`registerSandbox`, `recycleInstance`, `listSurfaces`);
 * - keep the Rust sandbox document store in sync (register / release);
 * - hand the relay shell's MessagePort to the MCP host controllers through
 *   `onPorts`.
 *
 * Methods owned by the native host are intercepted in `src-tauri/src/hub_peer.rs`
 * before they reach this WebView peer: `callTool`, `subscribeResource`,
 * `unsubscribeResource` are executed by the host `HostPluginUiExecutor` against
 * the workspace MCP runtime (with strict plugin-namespace/instance ownership
 * checks) and `cancelToolCall` is consumed there as a notification. The
 * WebView handlers below are defensive fail-closed `unavailable` responses and
 * must never answer those requests; see `ui/shell/CONTRACT.md`.
 */

export const SANDBOX_OWNER_COMMAND = "witcode_sandbox_owner";
export const SANDBOX_REGISTER_COMMAND = "witcode_sandbox_register_content";
export const SANDBOX_RELEASE_COMMAND = "witcode_sandbox_release_content";

const MCP_APPS_HTML_MAX_BYTES = 16 * 1024 * 1024;
const SANDBOX_ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$/;
const CSP_DOMAIN_PATTERN = /^[A-Za-z0-9*.:_/[\]-]+$/;
const APP_IDENTITY_PATTERN = /^[0-9a-f]{64}$/;
const PORT_QUEUE_TTL_MS = 30_000;
const PORT_QUEUE_LIMIT = 8;
const USER_GESTURE_TTL_MS = 10_000;

const SANDBOX_PERMISSIONS: readonly McpAppsResourcePermission[] = [
  "camera",
  "microphone",
  "geolocation",
  "clipboardWrite",
];

const PERMISSION_ALLOW_TOKENS: Record<McpAppsResourcePermission, string> = {
  camera: "camera",
  microphone: "microphone",
  geolocation: "geolocation",
  clipboardWrite: "clipboard-write",
};

export interface SandboxFrameDescriptor {
  sandboxId: string;
  initId: number;
  shellUrl: string;
  allow: string;
}

/** Interface consumed by the `webview` custom element. */
export interface SandboxFrameHost {
  resolveSandboxFrame(shellUrl: string): SandboxFrameDescriptor | null;
  deliverSandboxPort(event: PluginSandboxPortsEvent): void;
  noteSandboxInteraction(sandboxId: string): void;
}

export interface PluginUiWorkspaceTargetWire {
  workspacePath: string;
  workspaceIdentity?: string;
}

export type PluginUiSurfaceLister = (
  params: PluginUiWorkspaceTargetWire,
) => Promise<unknown>;

export interface PluginSandboxDependencies {
  invoke: TauriPlatformInvoke;
  listen: TauriPlatformListen;
  /** Called after an established plugin-ui connection is dropped by a failed re-assert. */
  onConnectionLost?: (failure: HubPeerConnectionLost) => void;
  /** Test seams. */
  createSandboxId?: () => string;
  now?: () => number;
  peerClient?: HubPeerClient;
}

export interface PluginSandboxStartOptions {
  listSurfaces?: PluginUiSurfaceLister;
}

interface SandboxCspWire {
  connectDomains: string[];
  resourceDomains: string[];
  frameDomains: string[];
  baseUriDomains: string[];
}

interface SandboxCspRelaxationsWire {
  unsafeEval?: boolean;
  wasmUnsafeEval?: boolean;
}

interface RegisterSandboxWireInput {
  instance: McpAppInstance;
  ownerWebContentsId: number;
  scopeId: string;
  html: string;
  contentKind?: "gen-ui" | "extension";
  workspacePath?: string;
  workspaceIdentity?: string;
  sessionId?: string;
  pluginId?: string;
  serverName?: string;
  csp?: SandboxCspWire;
  cspRelaxations?: SandboxCspRelaxationsWire;
  permissions: McpAppsResourcePermission[];
  prefersBorder?: boolean;
  heightHint?: number;
  minFrameHeight?: number;
  showInline?: boolean;
  backgroundRetention?: boolean;
}

interface PluginUiScopeWire {
  workspacePath: string;
  workspaceIdentity?: string;
  instance: McpAppInstance;
  sessionId: string;
  pluginId: string;
  serverName: string;
}

interface SandboxRecord {
  sandboxId: string;
  initId: number;
  shellUrl: string;
  allow: string;
  instanceKey: string;
  partition: string;
  createdAt: number;
}

interface SandboxContentInfo {
  initId: number;
  shellUrl: string;
}

interface QueuedPortEvent {
  event: PluginSandboxPortsEvent;
  receivedAt: number;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function invalid(message: string): HubPeerError {
  return new HubPeerError("invalid_request", message);
}

function requireString(
  record: Record<string, unknown>,
  key: string,
  options: { allowEmpty?: boolean; max?: number } = {},
): string {
  const value = record[key];
  if (typeof value !== "string") throw invalid(`${key} must be a string`);
  if (!options.allowEmpty && value.length === 0) {
    throw invalid(`${key} must not be empty`);
  }
  if (value.length > (options.max ?? 4096)) {
    throw invalid(`${key} is too long`);
  }
  return value;
}

function optionalString(
  record: Record<string, unknown>,
  key: string,
  max = 4096,
): string | undefined {
  const value = record[key];
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string" || value.length === 0 || value.length > max) {
    throw invalid(`${key} must be a non-empty string of at most ${max} characters`);
  }
  return value;
}

function optionalBoolean(
  record: Record<string, unknown>,
  key: string,
): boolean | undefined {
  const value = record[key];
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "boolean") throw invalid(`${key} must be a boolean`);
  return value;
}

function optionalInteger(
  record: Record<string, unknown>,
  key: string,
  max = 100_000,
): number | undefined {
  const value = record[key];
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0 || value > max) {
    throw invalid(`${key} must be an integer between 0 and ${max}`);
  }
  return value;
}

function parseInstance(value: unknown): McpAppInstance {
  if (!isRecord(value)) throw invalid("instance must be an object");
  const runtimeId = requireString(value, "runtimeId", { max: 4096 });
  const generation = value.generation;
  if (
    typeof generation !== "number" ||
    !Number.isSafeInteger(generation) ||
    generation <= 0
  ) {
    throw invalid("instance.generation must be a positive integer");
  }
  const appIdentity = value.appIdentity;
  if (typeof appIdentity !== "string" || !APP_IDENTITY_PATTERN.test(appIdentity)) {
    throw invalid("instance.appIdentity must be a 64-character lowercase hex digest");
  }
  const token = requireString(value, "token", { max: 16_384 });
  return { runtimeId, generation, appIdentity, token };
}

function parseDomains(value: unknown, key: string): string[] {
  if (value === undefined || value === null) return [];
  if (!Array.isArray(value)) throw invalid(`${key} must be an array of strings`);
  return value.map((entry) => {
    if (typeof entry !== "string") throw invalid(`${key} must contain only strings`);
    const domain = entry.trim();
    if (domain.length === 0 || domain.length > 2048) {
      throw invalid(`${key} contains an empty or oversized domain`);
    }
    if (!CSP_DOMAIN_PATTERN.test(domain)) {
      throw invalid(`${key} contains an invalid domain: ${domain}`);
    }
    return domain;
  });
}

function parseCsp(value: unknown): SandboxCspWire | undefined {
  if (value === undefined || value === null) return undefined;
  if (!isRecord(value)) throw invalid("csp must be an object");
  const allowedKeys = new Set([
    "connectDomains",
    "resourceDomains",
    "frameDomains",
    "baseUriDomains",
  ]);
  for (const key of Object.keys(value)) {
    if (!allowedKeys.has(key)) throw invalid(`csp.${key} is not supported`);
  }
  return {
    connectDomains: parseDomains(value.connectDomains, "csp.connectDomains"),
    resourceDomains: parseDomains(value.resourceDomains, "csp.resourceDomains"),
    frameDomains: parseDomains(value.frameDomains, "csp.frameDomains"),
    baseUriDomains: parseDomains(value.baseUriDomains, "csp.baseUriDomains"),
  };
}

function parseRelaxations(value: unknown): SandboxCspRelaxationsWire | undefined {
  if (value === undefined || value === null) return undefined;
  if (!isRecord(value)) throw invalid("cspRelaxations must be an object");
  for (const key of Object.keys(value)) {
    if (key !== "unsafeEval" && key !== "wasmUnsafeEval") {
      throw invalid(`cspRelaxations.${key} is not supported`);
    }
  }
  const relaxations: SandboxCspRelaxationsWire = {};
  if (value.unsafeEval !== undefined) {
    if (typeof value.unsafeEval !== "boolean") {
      throw invalid("cspRelaxations.unsafeEval must be a boolean");
    }
    relaxations.unsafeEval = value.unsafeEval;
  }
  if (value.wasmUnsafeEval !== undefined) {
    if (typeof value.wasmUnsafeEval !== "boolean") {
      throw invalid("cspRelaxations.wasmUnsafeEval must be a boolean");
    }
    relaxations.wasmUnsafeEval = value.wasmUnsafeEval;
  }
  return relaxations;
}

function parsePermissions(value: unknown): McpAppsResourcePermission[] {
  if (value === undefined || value === null) return [];
  if (!Array.isArray(value)) throw invalid("permissions must be an array");
  for (const permission of value) {
    if (
      typeof permission !== "string" ||
      !SANDBOX_PERMISSIONS.includes(permission as McpAppsResourcePermission)
    ) {
      throw invalid(`unsupported sandbox permission: ${String(permission)}`);
    }
  }
  return SANDBOX_PERMISSIONS.filter((permission) => value.includes(permission));
}

export function parseSandboxRegisterInput(value: unknown): RegisterSandboxWireInput {
  if (!isRecord(value)) throw invalid("registerSandbox params must be an object");
  const instance = parseInstance(value.instance);
  const owner = value.ownerWebContentsId;
  if (typeof owner !== "number" || !Number.isSafeInteger(owner) || owner <= 0) {
    throw invalid("ownerWebContentsId must be a positive integer");
  }
  const scopeId = requireString(value, "scopeId", { max: 1024 });
  const html = value.html;
  if (typeof html !== "string" || html.length === 0) {
    throw invalid("html must be a non-empty string");
  }
  const htmlBytes = new TextEncoder().encode(html).byteLength;
  if (htmlBytes > MCP_APPS_HTML_MAX_BYTES) {
    throw invalid(
      `html is too large (${htmlBytes} bytes, cap ${MCP_APPS_HTML_MAX_BYTES})`,
    );
  }
  let contentKind: "gen-ui" | "extension" | undefined;
  if (value.contentKind !== undefined && value.contentKind !== null) {
    if (value.contentKind !== "gen-ui" && value.contentKind !== "extension") {
      throw invalid("contentKind must be \"gen-ui\" or \"extension\"");
    }
    contentKind = value.contentKind;
  }
  return {
    instance,
    ownerWebContentsId: owner,
    scopeId,
    html,
    ...(contentKind ? { contentKind } : {}),
    ...(optionalString(value, "workspacePath")
      ? { workspacePath: value.workspacePath as string }
      : {}),
    ...(optionalString(value, "workspaceIdentity")
      ? { workspaceIdentity: value.workspaceIdentity as string }
      : {}),
    ...(optionalString(value, "sessionId", 512)
      ? { sessionId: value.sessionId as string }
      : {}),
    ...(optionalString(value, "pluginId") ? { pluginId: value.pluginId as string } : {}),
    ...(optionalString(value, "serverName")
      ? { serverName: value.serverName as string }
      : {}),
    ...(parseCsp(value.csp) ? { csp: parseCsp(value.csp) } : {}),
    ...(parseRelaxations(value.cspRelaxations)
      ? { cspRelaxations: parseRelaxations(value.cspRelaxations) }
      : {}),
    permissions: parsePermissions(value.permissions),
    ...(optionalBoolean(value, "prefersBorder") !== undefined
      ? { prefersBorder: value.prefersBorder as boolean }
      : {}),
    ...(optionalInteger(value, "heightHint") !== undefined
      ? { heightHint: value.heightHint as number }
      : {}),
    ...(optionalInteger(value, "minFrameHeight") !== undefined
      ? { minFrameHeight: value.minFrameHeight as number }
      : {}),
    ...(optionalBoolean(value, "showInline") !== undefined
      ? { showInline: value.showInline as boolean }
      : {}),
    ...(optionalBoolean(value, "backgroundRetention") !== undefined
      ? { backgroundRetention: value.backgroundRetention as boolean }
      : {}),
  };
}

function parseWorkspaceTarget(value: unknown): PluginUiWorkspaceTargetWire {
  if (!isRecord(value)) throw invalid("workspace target must be an object");
  const workspacePath = requireString(value, "workspacePath", { max: 4096 });
  const workspaceIdentity = optionalString(value, "workspaceIdentity", 4096);
  return workspaceIdentity ? { workspacePath, workspaceIdentity } : { workspacePath };
}

function parsePluginScope(value: unknown): PluginUiScopeWire {
  if (!isRecord(value)) throw invalid("plugin scope must be an object");
  return {
    workspacePath: requireString(value, "workspacePath", { max: 4096 }),
    ...(optionalString(value, "workspaceIdentity", 4096)
      ? { workspaceIdentity: value.workspaceIdentity as string }
      : {}),
    instance: parseInstance(value.instance),
    sessionId: requireString(value, "sessionId", { max: 512 }),
    pluginId: requireString(value, "pluginId"),
    serverName: requireString(value, "serverName"),
  };
}

function instanceKey(instance: McpAppInstance): string {
  return [
    instance.runtimeId,
    String(instance.generation),
    instance.appIdentity,
    instance.token,
  ].join("\u0000");
}

function sanitizePartitionSegment(value: string): string {
  const normalized = value
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48);
  return normalized || "sandbox";
}

function buildPartition(input: RegisterSandboxWireInput): string {
  const label = input.serverName ?? input.pluginId ?? input.instance.runtimeId;
  return `persist:witcode-plugin-${sanitizePartitionSegment(label)}-${input.instance.generation}`;
}

function buildAllow(permissions: readonly McpAppsResourcePermission[]): string {
  return SANDBOX_PERMISSIONS.filter((permission) => permissions.includes(permission))
    .map((permission) => PERMISSION_ALLOW_TOKENS[permission])
    .join("; ");
}

function buildResourceMeta(
  input: RegisterSandboxWireInput,
): PluginSandboxResourceMeta | undefined {
  const meta: PluginSandboxResourceMeta = {};
  if (input.permissions.length > 0) meta.permissions = [...input.permissions];
  if (input.prefersBorder !== undefined) meta.prefersBorder = input.prefersBorder;
  if (input.heightHint !== undefined) meta.heightHint = input.heightHint;
  if (input.minFrameHeight !== undefined) meta.minFrameHeight = input.minFrameHeight;
  if (input.showInline !== undefined) meta.showInline = input.showInline;
  if (input.backgroundRetention !== undefined) {
    meta.backgroundRetention = input.backgroundRetention;
  }
  return Object.keys(meta).length > 0 ? meta : undefined;
}

function parseContentInfo(value: unknown, sandboxId: string): SandboxContentInfo {
  if (!isRecord(value) || value.sandboxId !== sandboxId) {
    throw new Error("witcode_sandbox_register_content returned an invalid sandbox id");
  }
  const initId = value.initId;
  if (typeof initId !== "number" || !Number.isSafeInteger(initId) || initId <= 0) {
    throw new Error("witcode_sandbox_register_content returned an invalid initId");
  }
  const shellUrl = value.shellUrl;
  if (
    typeof shellUrl !== "string" ||
    !/^(?:http:\/\/witcode-sandbox\.localhost|witcode-sandbox:\/\/localhost)\/sandbox\//.test(
      shellUrl,
    ) ||
    !shellUrl.includes(`/sandbox/${sandboxId}/shell?init=${initId}`)
  ) {
    throw new Error("witcode_sandbox_register_content returned an invalid shellUrl");
  }
  return { initId, shellUrl };
}

function defaultSandboxId(): string {
  const cryptoApi = globalThis.crypto as Crypto | undefined;
  if (cryptoApi && typeof cryptoApi.randomUUID === "function") {
    try {
      return `sandbox-${cryptoApi.randomUUID()}`;
    } catch {
      // fall through
    }
  }
  return `sandbox-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 12)}`;
}

export class PluginSandboxHost implements PluginSandboxPlatformPort, SandboxFrameHost {
  readonly supportsRetainedMove = true;

  private readonly invoke: TauriPlatformInvoke;
  private readonly createSandboxId: () => string;
  private readonly now: () => number;
  private readonly peer: HubPeerClient;
  private readonly onConnectionLost?: (failure: HubPeerConnectionLost) => void;
  private readonly removeConnectionLostListener: () => void;
  private readonly records = new Map<string, SandboxRecord>();
  private readonly shellIndex = new Map<string, SandboxRecord>();
  private readonly portListeners = new Set<(event: PluginSandboxPortsEvent) => void>();
  private readonly queuedPorts: QueuedPortEvent[] = [];
  private readonly gestures = new Map<string, number>();
  private ownerIdPromise: Promise<number> | null = null;
  private surfaceLister: PluginUiSurfaceLister | null = null;
  private startPromise: Promise<HubPeerStatus> | null = null;
  private connecting = false;
  private disposed = false;
  private disposePromise: Promise<void> | null = null;

  constructor(dependencies: PluginSandboxDependencies) {
    this.invoke = dependencies.invoke;
    this.createSandboxId = dependencies.createSandboxId ?? defaultSandboxId;
    this.now = dependencies.now ?? (() => Date.now());
    this.onConnectionLost = dependencies.onConnectionLost;
    this.peer =
      dependencies.peerClient ??
      new HubPeerClient("plugin-ui", {
        invoke: dependencies.invoke,
        listen: dependencies.listen,
      });
    this.removeConnectionLostListener = this.peer.addConnectionLostListener((failure) => {
      this.handleConnectionLost(failure);
    });
  }

  /**
   * Connects the desktop plugin-ui peer. Does not run at construction time.
   * Reuses an in-flight / still-connected start; after a dropped connection clears local
   * state, the stale resolved promise is discarded and the peer reconnects instead.
   */
  async start(options: PluginSandboxStartOptions = {}): Promise<HubPeerStatus> {
    if (this.disposed) throw new Error("plugin sandbox host is disposed");
    if (options.listSurfaces) this.surfaceLister = options.listSurfaces;
    if (this.startPromise && (this.connecting || this.peer.connected)) {
      return this.startPromise;
    }
    this.connecting = true;
    const promise = this.peer.connect({
      request: (method, params) => this.handleRequest(method, params),
      notification: (method, params) => this.handleNotification(method, params),
    });
    this.startPromise = promise;
    try {
      return await promise;
    } catch (error) {
      if (this.startPromise === promise) {
        this.startPromise = null;
        this.connecting = false;
      }
      throw error;
    } finally {
      if (this.startPromise === promise) {
        this.connecting = false;
      }
    }
  }

  bindSurfaceLister(lister: PluginUiSurfaceLister | null): void {
    this.surfaceLister = lister;
  }

  get peerStatus(): HubPeerStatus | null {
    return this.peer.status;
  }

  async getOwnerWebContentsId(): Promise<number> {
    if (!this.ownerIdPromise) {
      this.ownerIdPromise = this.invoke(SANDBOX_OWNER_COMMAND)
        .then((value) => {
          if (typeof value !== "number" || !Number.isSafeInteger(value) || value <= 0) {
            throw new Error("witcode_sandbox_owner returned an invalid owner id");
          }
          return value;
        })
        .catch((error: unknown) => {
          this.ownerIdPromise = null;
          throw new Error(
            `failed to resolve the sandbox owner webContents id: ${
              error instanceof Error ? error.message : String(error)
            }`,
          );
        });
    }
    return this.ownerIdPromise;
  }

  async disposeSandbox(sandboxId: string, initId?: number): Promise<void> {
    if (typeof sandboxId !== "string" || !SANDBOX_ID_PATTERN.test(sandboxId)) {
      throw new Error(`invalid sandbox id: ${String(sandboxId)}`);
    }
    const record = this.records.get(sandboxId);
    if (
      record &&
      initId !== undefined &&
      (!Number.isSafeInteger(initId) || record.initId > initId)
    ) {
      return;
    }
    await this.invoke(SANDBOX_RELEASE_COMMAND, {
      sandboxId,
      ...(initId !== undefined ? { initId } : {}),
    });
    if (!record || initId === undefined || record.initId <= initId) {
      this.removeRecord(sandboxId);
    }
  }

  async consumeUserGesture(sandboxId: string): Promise<boolean> {
    const timestamp = this.gestures.get(sandboxId);
    if (timestamp === undefined) return false;
    this.gestures.delete(sandboxId);
    return this.now() - timestamp <= USER_GESTURE_TTL_MS;
  }

  onPorts(handler: (event: PluginSandboxPortsEvent) => void): () => void {
    this.portListeners.add(handler);
    this.flushPortQueue();
    return () => {
      this.portListeners.delete(handler);
    };
  }

  resolveSandboxFrame(shellUrl: string): SandboxFrameDescriptor | null {
    const record = this.shellIndex.get(shellUrl);
    if (!record) return null;
    return {
      sandboxId: record.sandboxId,
      initId: record.initId,
      shellUrl: record.shellUrl,
      allow: record.allow,
    };
  }

  deliverSandboxPort(event: PluginSandboxPortsEvent): void {
    const record = this.records.get(event.sandboxId);
    if (!record || record.initId !== event.initId) {
      try {
        event.port.close();
      } catch {
        // Port already closed.
      }
      return;
    }
    if (this.portListeners.size === 0) {
      this.queuedPorts.push({ event, receivedAt: this.now() });
      while (this.queuedPorts.length > PORT_QUEUE_LIMIT) {
        const dropped = this.queuedPorts.shift();
        try {
          dropped?.event.port.close();
        } catch {
          // Port already closed.
        }
      }
      return;
    }
    this.emitPort(event);
  }

  noteSandboxInteraction(sandboxId: string): void {
    if (this.records.has(sandboxId)) this.gestures.set(sandboxId, this.now());
  }

  async dispose(): Promise<void> {
    if (this.disposePromise) return this.disposePromise;
    this.disposed = true;
    this.removeConnectionLostListener();
    this.disposePromise = (async () => {
      await this.startPromise?.catch(() => undefined);
      let firstFailure: unknown = null;
      const recordFailure = (error: unknown, message: string): void => {
        console.warn(message, error);
        if (firstFailure === null) firstFailure = error;
      };
      const releases = [...this.records.values()].map((record) =>
        this.invoke(SANDBOX_RELEASE_COMMAND, {
          sandboxId: record.sandboxId,
          initId: record.initId,
        }).catch((error: unknown) => {
          recordFailure(error, `[witcode-shell] failed to release sandbox ${record.sandboxId}`);
        }),
      );
      await Promise.all(releases);
      for (const queued of this.queuedPorts) {
        try {
          queued.event.port.close();
        } catch {
          // Port already closed.
        }
      }
      this.queuedPorts.length = 0;
      this.records.clear();
      this.shellIndex.clear();
      this.gestures.clear();
      this.portListeners.clear();
      if (this.startPromise) {
        try {
          await this.peer.dispose();
        } catch (error: unknown) {
          recordFailure(error, "[witcode-shell] failed to dispose plugin-ui hub peer");
        }
      }
      // Local state is fully released above; surface the first failure so
      // TauriPlatformControl.dispose() can record a real `dispose` diagnostic.
      if (firstFailure !== null) throw firstFailure;
    })();
    return this.disposePromise;
  }

  private handleConnectionLost(failure: HubPeerConnectionLost): void {
    if (this.disposed) return;
    this.startPromise = null;
    this.connecting = false;
    const handler = this.onConnectionLost;
    if (!handler) return;
    try {
      handler(failure);
    } catch (error) {
      console.error(
        "[witcode-shell] plugin-ui hub peer connection-lost callback failed",
        error,
      );
    }
  }

  private async handleRequest(method: string, params: unknown): Promise<unknown> {
    switch (method) {
      case "registerSandbox":
      // Gen UI (`HostGenUiSandboxRegistrar`) and extension views use the
      // `sandbox.register` wire method with the same payload/handle shape.
      case "sandbox.register":
        return this.registerSandbox(params);
      case "recycleInstance":
        return this.recycleInstance(params);
      case "listSurfaces":
        return this.listSurfaces(params);
      case "callTool":
        throw new HubPeerError(
          "unavailable",
          "callTool is unavailable in the Tauri plugin-ui WebView peer: MCP App tool calls are executed by the native host hub_peer (HostMcpRuntime), and a callTool request must never be answered by the renderer",
        );
      case "subscribeResource":
      case "unsubscribeResource":
        throw new HubPeerError(
          "unavailable",
          `${method} is unavailable in the Tauri plugin-ui WebView peer: resource subscriptions are executed by the native host hub_peer, and the renderer must not answer them`,
        );
      default:
        throw unsupportedHubMethod("plugin-ui", method);
    }
  }

  private handleNotification(method: string, _params: unknown): void {
    // `cancelToolCall` is consumed by the native host hub_peer executor before it
    // could reach this peer; if one arrives here anyway there is nothing to
    // cancel in the renderer. Other host notifications are not addressed to it.
    if (method !== "cancelToolCall") {
      console.warn(`[witcode-shell] unhandled plugin-ui peer notification: ${method}`);
    }
  }

  private async registerSandbox(params: unknown): Promise<PluginSandboxHandle> {
    if (this.disposed) {
      throw new HubPeerError("unavailable", "plugin sandbox host is disposed");
    }
    const input = parseSandboxRegisterInput(params);
    let html = input.html;
    if (input.contentKind === "gen-ui") {
      // The Gen UI document runs in an opaque-origin sandbox iframe (no
      // allow-same-origin, so CSP 'self' matches nothing) and the shell has no
      // static asset route. Inline the runtime/styles/inner kit before
      // registering; any missing or malformed placeholder fails closed and
      // never registers the raw template.
      try {
        html = injectGenUiSandboxHtml({
          html: input.html,
          assets: GEN_UI_SANDBOX_ASSETS,
          maxBytes: MCP_APPS_HTML_MAX_BYTES,
        });
      } catch (error) {
        if (error instanceof GenUiInjectionError) {
          throw new HubPeerError(
            "unavailable",
            `Gen UI sandbox runtime injection failed: ${error.message}`,
          );
        }
        throw error;
      }
    }
    const ownerWebContentsId = await this.getOwnerWebContentsId();
    if (input.ownerWebContentsId !== ownerWebContentsId) {
      throw new HubPeerError(
        "invalid_request",
        "ownerWebContentsId does not match the hosting window",
      );
    }
    let sandboxId = this.createSandboxId();
    if (!SANDBOX_ID_PATTERN.test(sandboxId) || this.records.has(sandboxId)) {
      sandboxId = defaultSandboxId();
    }
    if (!SANDBOX_ID_PATTERN.test(sandboxId) || this.records.has(sandboxId)) {
      throw new HubPeerError("failed", "could not allocate a unique sandbox id");
    }

    let content: SandboxContentInfo;
    try {
      const rawInfo = await this.invoke(SANDBOX_REGISTER_COMMAND, {
        sandboxId,
        html,
        ...(input.csp ? { csp: input.csp } : {}),
        ...(input.cspRelaxations ? { cspRelaxations: input.cspRelaxations } : {}),
        ...(input.permissions.length > 0 ? { permissions: input.permissions } : {}),
      });
      content = parseContentInfo(rawInfo, sandboxId);
    } catch (error) {
      await this.invoke(SANDBOX_RELEASE_COMMAND, { sandboxId }).catch(() => undefined);
      throw error instanceof HubPeerError
        ? error
        : new HubPeerError(
            "failed",
            `failed to register the sandbox document: ${
              error instanceof Error ? error.message : String(error)
            }`,
          );
    }

    const record: SandboxRecord = {
      sandboxId,
      initId: content.initId,
      shellUrl: content.shellUrl,
      allow: buildAllow(input.permissions),
      instanceKey: instanceKey(input.instance),
      partition: buildPartition(input),
      createdAt: this.now(),
    };
    this.records.set(sandboxId, record);
    this.shellIndex.set(record.shellUrl, record);
    return {
      instance: input.instance,
      sandboxId,
      initId: record.initId,
      shellUrl: record.shellUrl,
      partition: record.partition,
      ...(buildResourceMeta(input) ? { resourceMeta: buildResourceMeta(input) } : {}),
    };
  }

  private async recycleInstance(params: unknown): Promise<boolean> {
    const scope = parsePluginScope(params);
    const key = instanceKey(scope.instance);
    const matches = [...this.records.values()].filter(
      (record) => record.instanceKey === key,
    );
    if (matches.length === 0) return false;
    for (const record of matches) {
      await this.invoke(SANDBOX_RELEASE_COMMAND, {
        sandboxId: record.sandboxId,
        initId: record.initId,
      });
      this.removeRecord(record.sandboxId);
    }
    return true;
  }

  private async listSurfaces(params: unknown): Promise<unknown> {
    const target = parseWorkspaceTarget(params);
    const lister = this.surfaceLister;
    if (!lister) {
      throw new HubPeerError(
        "unavailable",
        "plugin-ui peer has no listSurfaces binding; the shell entrypoint must bind the agent service",
      );
    }
    const result = await lister(target);
    if (Array.isArray(result)) return result;
    if (isRecord(result) && Array.isArray(result.surfaces)) return result.surfaces;
    throw new HubPeerError(
      "protocol",
      "listSurfaces binding returned a non-array result",
    );
  }

  private removeRecord(sandboxId: string): void {
    const record = this.records.get(sandboxId);
    if (!record) return;
    this.records.delete(sandboxId);
    this.shellIndex.delete(record.shellUrl);
    this.gestures.delete(sandboxId);
    for (let index = this.queuedPorts.length - 1; index >= 0; index -= 1) {
      const queued = this.queuedPorts[index]!;
      if (queued.event.sandboxId !== sandboxId) continue;
      this.queuedPorts.splice(index, 1);
      try {
        queued.event.port.close();
      } catch {
        // Port already closed.
      }
    }
  }

  private flushPortQueue(): void {
    if (this.portListeners.size === 0) return;
    const now = this.now();
    const pending = this.queuedPorts.splice(0, this.queuedPorts.length);
    for (const queued of pending) {
      if (now - queued.receivedAt > PORT_QUEUE_TTL_MS) {
        try {
          queued.event.port.close();
        } catch {
          // Port already closed.
        }
        continue;
      }
      this.emitPort(queued.event);
    }
  }

  private emitPort(event: PluginSandboxPortsEvent): void {
    for (const listener of [...this.portListeners]) {
      try {
        listener(event);
      } catch (error) {
        console.error("[witcode-shell] plugin sandbox port listener failed", error);
      }
    }
  }
}
