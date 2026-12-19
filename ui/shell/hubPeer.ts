import type { TauriPlatformInvoke, TauriPlatformListen } from "./tauriPlatform.js";

/**
 * WebView side of the host channel hubs (`crates/witcode-host`).
 *
 * The Rust bridge subscribes to one hub role and emits each request as a Tauri
 * event; this client answers through `witcode_hub_peer_respond`. See
 * `src-tauri/src/hub_peer.rs` for the wire contract.
 */

export type HubPeerRole = "plugin-ui" | "extension-host" | "session-agent";

export interface HubPeerEventNames {
  request: string;
  notification: string;
}

export const HUB_PEER_EVENTS: Record<HubPeerRole, HubPeerEventNames> = {
  "plugin-ui": {
    request: "witcode://plugin-ui-request",
    notification: "witcode://plugin-ui-notification",
  },
  "extension-host": {
    request: "witcode://extension-host-request",
    notification: "witcode://extension-host-notification",
  },
  "session-agent": {
    request: "witcode://session-request",
    notification: "witcode://session-notification",
  },
};

export const HUB_PEER_CONNECT_COMMAND = "witcode_hub_peer_connect";
export const HUB_PEER_DISCONNECT_COMMAND = "witcode_hub_peer_disconnect";
export const HUB_PEER_RESPOND_COMMAND = "witcode_hub_peer_respond";
export const HUB_PEER_STATUS_COMMAND = "witcode_hub_peer_status";

export interface HubPeerStatus {
  role: HubPeerRole;
  connected: boolean;
  ownerLabel: string | null;
  generation: number;
  pendingCount: number;
  listenerCount: number;
}

export interface HubPeerRequestPayload {
  requestId: number;
  method: string;
  params: unknown;
}

export interface HubPeerNotificationPayload {
  method: string;
  params: unknown;
}

export interface HubPeerHandlers {
  request(method: string, params: unknown): unknown | Promise<unknown>;
  notification?(method: string, params: unknown): void | Promise<void>;
}

export interface HubPeerConnectionLost {
  role: HubPeerRole;
  /** Error describing why the established connection was dropped. */
  error: Error;
}

export interface HubPeerClientOptions {
  invoke: TauriPlatformInvoke;
  listen: TauriPlatformListen;
  /**
   * Called after an established connection is dropped because a best-effort re-assert failed
   * (a superseded connect overwrote the Rust peer out of order and reinstalling it failed).
   * Local listeners/state have already been cleared when this fires; callers can record a
   * diagnostic and call `connect()` again to rebuild the peer.
   */
  onConnectionLost?: (failure: HubPeerConnectionLost) => void;
}

type UnlistenFn = () => void | Promise<void>;

interface ConnectAttempt {
  epoch: number;
  done: boolean;
  waiters: Array<() => void>;
}

interface FailedConnectOutcome {
  epoch: number;
  /** True once Rust executed `witcode_hub_peer_connect` (owner/listener may be installed). */
  connectResolved: boolean;
  status: HubPeerStatus | null;
  attempt: ConnectAttempt;
}

/** Structured error returned to the host for this request. */
export class HubPeerError extends Error {
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.name = "HubPeerError";
    this.code = code;
  }
}

export function unsupportedHubMethod(role: HubPeerRole, method: string): HubPeerError {
  return new HubPeerError(
    "unavailable",
    `Tauri ${role} peer has no handler for \`${method}\``,
  );
}

function describeError(error: unknown): string {
  if (error instanceof Error && error.message.trim().length > 0) return error.message;
  if (typeof error === "string" && error.trim().length > 0) return error;
  if (typeof error === "object" && error !== null) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string" && message.trim().length > 0) return message;
    try {
      return JSON.stringify(error);
    } catch {
      return String(error);
    }
  }
  return "unknown hub peer error";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseHubPeerRequestPayload(value: unknown): HubPeerRequestPayload | null {
  if (!isRecord(value)) return null;
  const requestId = value.requestId;
  const method = value.method;
  if (
    typeof requestId !== "number" ||
    !Number.isSafeInteger(requestId) ||
    requestId < 0 ||
    typeof method !== "string" ||
    method.length === 0
  ) {
    return null;
  }
  return { requestId, method, params: value.params };
}

export function parseHubPeerNotificationPayload(
  value: unknown,
): HubPeerNotificationPayload | null {
  if (!isRecord(value)) return null;
  const method = value.method;
  if (typeof method !== "string" || method.length === 0) return null;
  return { method, params: value.params };
}

export function parseHubPeerStatus(
  value: unknown,
  expectedRole: HubPeerRole,
): HubPeerStatus | null {
  if (!isRecord(value) || value.role !== expectedRole) return null;
  const { connected, ownerLabel, generation, pendingCount, listenerCount } = value;
  if (typeof connected !== "boolean") return null;
  if (ownerLabel !== null && typeof ownerLabel !== "string") return null;
  if (typeof generation !== "number" || !Number.isSafeInteger(generation) || generation < 0) {
    return null;
  }
  if (
    typeof pendingCount !== "number" ||
    !Number.isSafeInteger(pendingCount) ||
    pendingCount < 0
  ) {
    return null;
  }
  if (
    typeof listenerCount !== "number" ||
    !Number.isSafeInteger(listenerCount) ||
    listenerCount < 0
  ) {
    return null;
  }
  return {
    role: expectedRole,
    connected,
    ownerLabel,
    generation,
    pendingCount,
    listenerCount,
  };
}

/**
 * One peer role over Tauri. Listeners are registered before the connect
 * command, so no request emitted during connect can be missed; every handler is
 * bound to a connect epoch so late events from a replaced peer are ignored.
 */
export class HubPeerClient {
  readonly role: HubPeerRole;
  private readonly invoke: TauriPlatformInvoke;
  private readonly listen: TauriPlatformListen;
  private epoch = 0;
  private disposed = false;
  private handlers: HubPeerHandlers | null = null;
  private unlisteners: UnlistenFn[] = [];
  private pending = new Set<number>();
  private statusValue: HubPeerStatus | null = null;
  private connectedEpoch: number | null = null;
  private inFlightConnects = new Set<ConnectAttempt>();
  private readonly connectionLostListeners = new Set<
    (failure: HubPeerConnectionLost) => void
  >();

  constructor(role: HubPeerRole, options: HubPeerClientOptions) {
    this.role = role;
    this.invoke = options.invoke;
    this.listen = options.listen;
    if (options.onConnectionLost) {
      this.connectionLostListeners.add(options.onConnectionLost);
    }
  }

  get connected(): boolean {
    return this.statusValue?.connected === true;
  }

  get status(): HubPeerStatus | null {
    return this.statusValue ? { ...this.statusValue } : null;
  }

  /**
   * Registers an additional connection-lost listener (returns an unsubscribe function).
   * Used by owners that wrap a HubPeerClient (e.g. SessionMentionPeer) and by tests.
   */
  addConnectionLostListener(
    listener: (failure: HubPeerConnectionLost) => void,
  ): () => void {
    this.connectionLostListeners.add(listener);
    return () => {
      this.connectionLostListeners.delete(listener);
    };
  }

  async connect(handlers: HubPeerHandlers): Promise<HubPeerStatus> {
    if (this.disposed) throw new Error(`${this.role} hub peer is disposed`);
    if (this.statusValue?.connected) {
      await this.disconnect().catch((error: unknown) => {
        console.warn(`[witcode-shell] failed to replace ${this.role} hub peer`, error);
      });
    }
    if (this.disposed) throw new Error(`${this.role} hub peer is disposed`);
    const epoch = ++this.epoch;
    const attempt: ConnectAttempt = { epoch, done: false, waiters: [] };
    this.inFlightConnects.add(attempt);
    this.handlers = handlers;
    const listeners: UnlistenFn[] = [];
    const events = HUB_PEER_EVENTS[this.role];
    let connectResolved = false;
    let resolvedStatus: HubPeerStatus | null = null;
    try {
      listeners.push(
        await this.listen(events.request, (event) => {
          this.handleRequestEvent(epoch, event.payload);
        }),
      );
      listeners.push(
        await this.listen(events.notification, (event) => {
          this.handleNotificationEvent(epoch, event.payload);
        }),
      );
      if (this.disposed || epoch !== this.epoch) {
        throw new Error(`${this.role} hub peer connection was cancelled`);
      }
      const rawStatus = await this.invoke(HUB_PEER_CONNECT_COMMAND, { role: this.role });
      // Rust executed `connect` (owner/listener installed); any later failure must clean it up.
      connectResolved = true;
      const status = parseHubPeerStatus(rawStatus, this.role);
      if (!status) {
        throw new Error(
          `witcode_hub_peer_connect returned an invalid status for ${this.role}`,
        );
      }
      resolvedStatus = status;
      if (this.disposed || epoch !== this.epoch) {
        throw new Error(`${this.role} hub peer connection was cancelled`);
      }
      this.unlisteners = listeners;
      this.statusValue = status;
      this.connectedEpoch = epoch;
      return { ...status };
    } catch (error) {
      for (const unlisten of listeners) await this.safeUnlisten(unlisten);
      if (this.handlers === handlers) this.handlers = null;
      await this.reconcileFailedConnect({
        epoch,
        connectResolved,
        status: resolvedStatus,
        attempt,
      });
      throw new Error(
        `failed to connect the ${this.role} hub peer: ${describeError(error)}`,
      );
    } finally {
      attempt.done = true;
      this.inFlightConnects.delete(attempt);
      this.releaseAttemptWaiters(attempt);
    }
  }

  /**
   * Decides what to do with the Rust-side owner after a connect attempt fails or is superseded.
   *
   * - If a newer connect is still in flight, wait for it instead of blindly disconnecting the
   *   peer it is about to install (and to learn whether it succeeded).
   * - Disposed: always best-effort disconnect.
   * - A newer connection owns the client (`connectedEpoch > epoch`): never tear it down. If the
   *   late attempt was installed *after* it in Rust (higher generation), re-assert the newer
   *   connection so the Rust owner/listener matches local state.
   * - Otherwise (no newer connected peer: interleaved `disconnect()`, failed replacement, or a
   *   stale attempt after replacement): best-effort disconnect so Rust does not keep an orphan
   *   owner/listener whose requests would hang until timeout.
   */
  private async reconcileFailedConnect(outcome: FailedConnectOutcome): Promise<void> {
    if (!outcome.connectResolved) return;
    if (!this.disposed) {
      const newerInFlight = [...this.inFlightConnects].filter(
        (attempt) => attempt.epoch > outcome.epoch && !attempt.done,
      );
      if (newerInFlight.length > 0) {
        await Promise.all(
          newerInFlight.map(
            (attempt) =>
              new Promise<void>((resolve) => {
                attempt.waiters.push(resolve);
              }),
          ),
        );
      }
    }
    if (this.disposed) {
      await this.disconnectAfterConnectFailure();
      return;
    }
    const current = this.statusValue;
    const ownedByNewerConnection =
      current?.connected === true &&
      this.connectedEpoch !== null &&
      this.connectedEpoch > outcome.epoch;
    if (ownedByNewerConnection) {
      if (
        outcome.status !== null &&
        current !== null &&
        this.connectedEpoch === this.epoch &&
        outcome.status.generation > current.generation
      ) {
        await this.reassertConnection(this.connectedEpoch);
      }
      return;
    }
    await this.disconnectAfterConnectFailure();
  }

  /** Re-install the current Rust peer after a superseded attempt overwrote it out of order. */
  private async reassertConnection(epoch: number): Promise<void> {
    if (this.disposed || epoch !== this.epoch || this.connectedEpoch !== epoch) return;
    try {
      const rawStatus = await this.invoke(HUB_PEER_CONNECT_COMMAND, { role: this.role });
      const status = parseHubPeerStatus(rawStatus, this.role);
      if (!status) {
        throw new Error(
          `witcode_hub_peer_connect returned an invalid status for ${this.role}`,
        );
      }
      if (this.disposed || epoch !== this.epoch || this.connectedEpoch !== epoch) return;
      this.statusValue = status;
    } catch (error) {
      const message = `failed to re-assert the ${this.role} hub peer connection: ${describeError(error)}`;
      console.warn(`[witcode-shell] ${message}`, error);
      if (!this.disposed && epoch === this.epoch && this.connectedEpoch === epoch) {
        const listeners = this.unlisteners;
        this.unlisteners = [];
        this.connectedEpoch = null;
        this.handlers = null;
        this.statusValue = null;
        // Notify before awaiting listener cleanup so the owner can clear cached start state
        // and record a diagnostic immediately; a later `connect()` rebuilds the peer.
        this.notifyConnectionLost({ role: this.role, error: new Error(message) });
        for (const unlisten of listeners) await this.safeUnlisten(unlisten);
      }
    }
  }

  private notifyConnectionLost(failure: HubPeerConnectionLost): void {
    for (const listener of [...this.connectionLostListeners]) {
      try {
        listener(failure);
      } catch (callbackError) {
        console.error(
          `[witcode-shell] ${this.role} hub peer connection-lost listener failed`,
          callbackError,
        );
      }
    }
  }

  private async disconnectAfterConnectFailure(): Promise<void> {
    try {
      await this.invoke(HUB_PEER_DISCONNECT_COMMAND, { role: this.role });
    } catch (cleanupError) {
      console.warn(
        `[witcode-shell] failed to disconnect ${this.role} hub peer after connect failure`,
        cleanupError,
      );
    }
  }

  private releaseAttemptWaiters(attempt: ConnectAttempt): void {
    for (const resolve of attempt.waiters.splice(0)) resolve();
  }

  async disconnect(): Promise<void> {
    this.epoch += 1;
    this.handlers = null;
    this.pending.clear();
    this.connectedEpoch = null;
    this.statusValue = this.statusValue ? { ...this.statusValue, connected: false } : null;
    // A disconnect intentionally cancels every in-flight connect; wake attempts waiting on each
    // other so they can re-evaluate and clean up without waiting for late Rust replies.
    for (const attempt of this.inFlightConnects) this.releaseAttemptWaiters(attempt);
    let failure: unknown = null;
    try {
      await this.invoke(HUB_PEER_DISCONNECT_COMMAND, { role: this.role });
    } catch (error) {
      failure = error;
    }
    const listeners = this.unlisteners;
    this.unlisteners = [];
    for (const unlisten of listeners) await this.safeUnlisten(unlisten);
    if (failure !== null) {
      const message = `failed to disconnect the ${this.role} hub peer: ${describeError(failure)}`;
      // Local listeners are already released and the next connect/disconnect retries against
      // Rust; record the failure so it is not silently lost when callers swallow/ignore it.
      console.error(`[witcode-shell] ${message}`, failure);
      throw new Error(message);
    }
  }

  async dispose(): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    try {
      await this.disconnect();
    } catch (error) {
      console.warn(`[witcode-shell] failed to dispose ${this.role} hub peer`, error);
      // Propagate after local cleanup so callers (SessionMentionPeer / PluginSandboxHost /
      // TauriPlatformControl) can record a real `dispose` diagnostic instead of swallowing.
      throw error;
    }
  }

  private async safeUnlisten(unlisten: UnlistenFn): Promise<void> {
    try {
      await unlisten();
    } catch (error) {
      console.warn(`[witcode-shell] failed to remove ${this.role} hub peer listener`, error);
    }
  }

  private handleRequestEvent(epoch: number, payload: unknown): void {
    if (this.disposed || epoch !== this.epoch || !this.handlers) return;
    const request = parseHubPeerRequestPayload(payload);
    if (!request) {
      console.error(`[witcode-shell] ignored malformed ${this.role} hub request`, payload);
      return;
    }
    if (this.pending.has(request.requestId)) {
      console.error(
        `[witcode-shell] ignored duplicate ${this.role} hub request ${request.requestId}`,
      );
      return;
    }
    this.pending.add(request.requestId);
    const handlers = this.handlers;
    void this.answerRequest(epoch, request, handlers);
  }

  private async answerRequest(
    epoch: number,
    request: HubPeerRequestPayload,
    handlers: HubPeerHandlers,
  ): Promise<void> {
    let outcome: Record<string, unknown>;
    try {
      const result = await handlers.request(request.method, request.params);
      outcome = { kind: "result", result: result === undefined ? null : result };
    } catch (error) {
      const code = error instanceof HubPeerError ? error.code : "failed";
      outcome = { kind: "error", code, message: describeError(error) };
    }
    if (this.disposed || epoch !== this.epoch) {
      this.pending.delete(request.requestId);
      return;
    }
    try {
      await this.invoke(HUB_PEER_RESPOND_COMMAND, {
        role: this.role,
        requestId: request.requestId,
        outcome,
      });
    } catch (error) {
      console.error(
        `[witcode-shell] failed to answer ${this.role} hub request ${request.requestId} (${request.method})`,
        error,
      );
    } finally {
      this.pending.delete(request.requestId);
    }
  }

  private handleNotificationEvent(epoch: number, payload: unknown): void {
    if (this.disposed || epoch !== this.epoch) return;
    const notification = parseHubPeerNotificationPayload(payload);
    if (!notification) {
      console.error(
        `[witcode-shell] ignored malformed ${this.role} hub notification`,
        payload,
      );
      return;
    }
    const handler = this.handlers?.notification;
    if (!handler) return;
    try {
      const result = handler(notification.method, notification.params);
      if (result && typeof (result as PromiseLike<unknown>).then === "function") {
        Promise.resolve(result).catch((error: unknown) => {
          console.error(
            `[witcode-shell] ${this.role} hub notification handler failed for ${notification.method}`,
            error,
          );
        });
      }
    } catch (error) {
      console.error(
        `[witcode-shell] ${this.role} hub notification handler threw for ${notification.method}`,
        error,
      );
    }
  }
}
