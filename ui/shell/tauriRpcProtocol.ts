import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import {
  VSBuffer,
  type Event,
  type IDisposable,
  type IMessagePassingProtocol,
} from "@witcode/rpc";
import {
  decodeBase64,
  encodeBase64,
  parseRpcFramePayload,
  type RpcFramePayload,
} from "./tauriRpcCodec.js";

/** Rust -> renderer frame push event (payload: { connectionId, frame: base64 }). */
export const TAURI_RPC_FRAME_EVENT = "witcode://rpc-frame";

const MAX_PRE_OPEN_FRAMES = 64;
const MAX_PENDING_INCOMING_MESSAGES = 64;

export type TauriRpcInvoke = (
  command: string,
  args?: Record<string, unknown>,
) => Promise<unknown>;

export type TauriRpcListen = <T>(
  event: string,
  handler: (event: { payload: T }) => void,
) => Promise<UnlistenFn>;

export interface TauriRpcProtocolOptions {
  /** Optional client mode passed to Rust `witcode_rpc_open`. */
  clientMode?: string;
  /** Test seams; production callers should omit these. */
  invoke?: TauriRpcInvoke;
  listen?: TauriRpcListen;
}

const defaultInvoke: TauriRpcInvoke = (command, args) => invoke<unknown>(command, args);

const defaultListen: TauriRpcListen = (event, handler) =>
  listen(event, handler as Parameters<typeof listen>[1]);

function readConnectionId(value: unknown): string | null {
  if (typeof value !== "object" || value === null) return null;
  const connectionId = (value as { connectionId?: unknown }).connectionId;
  return typeof connectionId === "string" && connectionId.length > 0 ? connectionId : null;
}

/**
 * `@witcode/rpc` IMessagePassingProtocol over Tauri IPC.
 *
 * Handshake order:
 * 1. register the global `witcode://rpc-frame` listener first (frames arriving
 *    before `witcode_rpc_open` resolves are buffered locally);
 * 2. invoke `witcode_rpc_open` to obtain `connectionId`;
 * 3. deliver buffered frames for that connection (Rust sends Initialize on open).
 *
 * Every `send` is serialized so frames leave in the order ChannelClient wrote them.
 */
export class TauriRpcProtocol implements IMessagePassingProtocol, IDisposable {
  private readonly invokeFn: TauriRpcInvoke;
  private readonly listenFn: TauriRpcListen;
  private readonly messageListeners = new Set<(buffer: VSBuffer) => void>();
  private pendingIncoming: VSBuffer[] = [];

  /**
   * Mirrors `Event<VSBuffer>` but buffers frames until the first listener attaches.
   * `TauriRpcProtocol.open()` resolves after the Rust Initialize frame may already
   * have arrived, while `ChannelClient` can only subscribe after `open()` returns.
   */
  readonly onMessage: Event<VSBuffer> = (listener) => {
    if (this.disposed) {
      return { dispose() {} };
    }
    this.messageListeners.add(listener);
    if (this.pendingIncoming.length > 0) {
      const pending = this.pendingIncoming;
      this.pendingIncoming = [];
      for (const message of pending) {
        this.deliverToListener(listener, message);
      }
    }
    return {
      dispose: () => {
        this.messageListeners.delete(listener);
      },
    };
  };

  private connectionId: string | null = null;
  private unlisten: UnlistenFn | null = null;
  private disposed = false;
  private closePromise: Promise<void> | null = null;
  private preOpenFrames: RpcFramePayload[] = [];
  private sendChain: Promise<void> = Promise.resolve();

  private constructor(invokeFn: TauriRpcInvoke, listenFn: TauriRpcListen) {
    this.invokeFn = invokeFn;
    this.listenFn = listenFn;
  }

  static async open(options: TauriRpcProtocolOptions = {}): Promise<TauriRpcProtocol> {
    const protocol = new TauriRpcProtocol(options.invoke ?? defaultInvoke, options.listen ?? defaultListen);
    await protocol.initialize(options.clientMode);
    return protocol;
  }

  get currentConnectionId(): string | null {
    return this.connectionId;
  }

  private async initialize(clientMode: string | undefined): Promise<void> {
    try {
      this.unlisten = await this.listenFn<RpcFramePayload>(TAURI_RPC_FRAME_EVENT, (event) => {
        this.handleFrameEvent(event.payload);
      });
      if (this.disposed) {
        throw new Error("Tauri RPC protocol was disposed while opening");
      }

      const openArgs: Record<string, unknown> = {};
      if (clientMode !== undefined) openArgs.clientMode = clientMode;
      const opened = await this.invokeFn("witcode_rpc_open", openArgs);
      const connectionId = readConnectionId(opened);
      if (!connectionId) {
        throw new Error("witcode_rpc_open returned an invalid connectionId");
      }
      if (this.disposed) {
        await this.invokeFn("witcode_rpc_close", { connectionId }).catch((error: unknown) => {
          console.error("[witcode-shell] witcode_rpc_close after early dispose failed", error);
        });
        throw new Error("Tauri RPC protocol was disposed while opening");
      }

      this.connectionId = connectionId;
      this.drainPreOpenFrames();
    } catch (error) {
      this.disposed = true;
      this.preOpenFrames.length = 0;
      this.pendingIncoming = [];
      await this.removeFrameListener();
      this.messageListeners.clear();
      throw error;
    }
  }

  private async removeFrameListener(): Promise<void> {
    const unlisten = this.unlisten;
    this.unlisten = null;
    if (!unlisten) return;
    try {
      await unlisten();
    } catch (error) {
      console.error("[witcode-shell] failed to remove rpc frame listener", error);
    }
  }

  private handleFrameEvent(rawPayload: unknown): void {
    if (this.disposed) return;
    const payload = parseRpcFramePayload(rawPayload);
    if (!payload) {
      console.error("[witcode-shell] ignored malformed witcode://rpc-frame payload", rawPayload);
      return;
    }
    if (this.connectionId === null) {
      if (this.preOpenFrames.length >= MAX_PRE_OPEN_FRAMES) {
        // Tauri events are broadcast to every webview listener, so a busy sibling connection
        // can fill this buffer while `witcode_rpc_open` is in flight. Keep the newest frames so
        // our own Initialize frame is never the one discarded.
        this.preOpenFrames.shift();
        console.error("[witcode-shell] rpc pre-open frame buffer full; dropping oldest frame");
      }
      this.preOpenFrames.push(payload);
      return;
    }
    if (payload.connectionId !== this.connectionId) return;
    this.deliverFrame(payload.frame);
  }

  private drainPreOpenFrames(): void {
    const pending = this.preOpenFrames;
    this.preOpenFrames = [];
    const connectionId = this.connectionId;
    if (!connectionId) return;
    for (const payload of pending) {
      if (payload.connectionId !== connectionId) continue;
      this.deliverFrame(payload.frame);
    }
  }

  private deliverFrame(frame: string): void {
    let bytes: Uint8Array;
    try {
      bytes = decodeBase64(frame);
    } catch (error) {
      console.error("[witcode-shell] failed to decode rpc frame", error);
      return;
    }
    const message = VSBuffer.wrap(bytes);
    if (this.messageListeners.size === 0) {
      if (this.pendingIncoming.length >= MAX_PENDING_INCOMING_MESSAGES) {
        console.error("[witcode-shell] rpc incoming buffer full before listener attached; dropping frame");
        return;
      }
      this.pendingIncoming.push(message);
      return;
    }
    for (const listener of [...this.messageListeners]) {
      this.deliverToListener(listener, message);
    }
  }

  private deliverToListener(listener: (buffer: VSBuffer) => void, message: VSBuffer): void {
    try {
      listener(message);
    } catch (error) {
      // One listener throwing must not starve other listeners of the same frame or kill the
      // Tauri event callback for subsequent frames.
      console.error("[witcode-shell] rpc message listener threw", error);
    }
  }

  send(buffer: VSBuffer): void {
    if (this.disposed) {
      console.error("[witcode-shell] rpc send called after protocol dispose");
      return;
    }
    const connectionId = this.connectionId;
    if (!connectionId) {
      console.error("[witcode-shell] rpc send called before connection opened");
      return;
    }
    let frame: string;
    try {
      frame = encodeBase64(buffer.buffer);
    } catch (error) {
      console.error("[witcode-shell] failed to encode rpc frame", error);
      return;
    }
    this.sendChain = this.sendChain.then(async () => {
      try {
        await this.invokeFn("witcode_rpc_send", { connectionId, frame });
      } catch (error) {
        console.error("[witcode-shell] witcode_rpc_send failed", error);
      }
    });
  }

  /** Resolves once every frame queued by `send()` has been handed to Tauri IPC. */
  drain(): Promise<void> {
    return this.sendChain;
  }

  /** Closes the Tauri connection and releases the event listener. Safe to call repeatedly. */
  close(): Promise<void> {
    if (this.closePromise) return this.closePromise;
    this.disposed = true;
    this.closePromise = (async () => {
      await this.removeFrameListener();
      await this.sendChain;
      const connectionId = this.connectionId;
      this.connectionId = null;
      this.preOpenFrames = [];
      this.pendingIncoming = [];
      this.messageListeners.clear();
      if (connectionId) {
        try {
          await this.invokeFn("witcode_rpc_close", { connectionId });
        } catch (error) {
          console.error("[witcode-shell] witcode_rpc_close failed", error);
        }
      }
    })();
    return this.closePromise;
  }

  dispose(): void {
    void this.close();
  }
}
