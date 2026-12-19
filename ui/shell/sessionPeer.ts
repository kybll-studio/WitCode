import {
  HubPeerClient,
  HubPeerError,
  unsupportedHubMethod,
  type HubPeerConnectionLost,
  type HubPeerStatus,
} from "./hubPeer.js";
import type { TauriPlatformInvoke, TauriPlatformListen } from "./tauriPlatform.js";

/**
 * Minimal desktop `session-agent` peer.
 *
 * The host resolves composer mention candidates through the session hub
 * (`mention.callTool`). Executing that tool requires the session agent's MCP
 * approval chain, which lives in the agent runtime — a WebView peer that called
 * the public `getPluginMentionItems` RPC to answer it would recurse forever.
 *
 * This peer therefore connects for real (so the hub has an owner and lifecycle
 * instead of "no peer connected") but fails the call explicitly with
 * `unavailable`; the host maps that to `session-unavailable`. See
 * `ui/shell/CONTRACT.md` for the required host-side executor.
 */

export const SESSION_MENTION_METHOD = "mention.callTool";

export interface SessionMentionPeerOptions {
  invoke: TauriPlatformInvoke;
  listen: TauriPlatformListen;
  peerClient?: HubPeerClient;
  /**
   * Called after an established session-agent connection is dropped (currently: a failed
   * re-assert after a superseded connect overwrote the Rust peer out of order). The cached
   * start promise is discarded first so the next `start()` reconnects.
   */
  onConnectionLost?: (failure: HubPeerConnectionLost) => void;
}

export class SessionMentionPeer {
  private readonly peer: HubPeerClient;
  private readonly onConnectionLost?: (failure: HubPeerConnectionLost) => void;
  private readonly removeConnectionLostListener: () => void;
  private startPromise: Promise<HubPeerStatus> | null = null;
  private connecting = false;
  private disposed = false;

  constructor(options: SessionMentionPeerOptions) {
    this.onConnectionLost = options.onConnectionLost;
    this.peer =
      options.peerClient ??
      new HubPeerClient("session-agent", {
        invoke: options.invoke,
        listen: options.listen,
      });
    this.removeConnectionLostListener = this.peer.addConnectionLostListener((failure) => {
      this.handleConnectionLost(failure);
    });
  }

  get status(): HubPeerStatus | null {
    return this.peer.status;
  }

  /**
   * Connects the peer, or reuses an in-flight / still-connected start. If a previously
   * successful connection was cleared (e.g. after a failed re-assert), the stale resolved
   * promise is discarded and the peer reconnects instead of reporting a dead connection.
   */
  async start(): Promise<HubPeerStatus> {
    if (this.disposed) throw new Error("session mention peer is disposed");
    if (this.startPromise && (this.connecting || this.peer.connected)) {
      return this.startPromise;
    }
    this.connecting = true;
    const promise = this.peer.connect({
      request: (method) => this.handleRequest(method),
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

  async dispose(): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    this.removeConnectionLostListener();
    if (!this.startPromise) return;
    await this.startPromise.catch(() => undefined);
    // Propagate peer dispose failures (e.g. Rust disconnect errors) so
    // TauriPlatformControl.dispose() can record a real `dispose` diagnostic.
    await this.peer.dispose();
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
        "[witcode-shell] session-agent hub peer connection-lost callback failed",
        error,
      );
    }
  }

  private handleRequest(method: string): unknown {
    if (method === SESSION_MENTION_METHOD) {
      throw new HubPeerError(
        "unavailable",
        "mention.callTool cannot run in the Tauri desktop shell: plugin mention tools must execute inside the session agent's MCP approval chain, and ui/shell has no session executor backend",
      );
    }
    throw unsupportedHubMethod("session-agent", method);
  }
}
