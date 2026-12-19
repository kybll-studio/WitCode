import type { Event, IDisposable } from "@witcode/rpc";
import type { WitCodeProtocolMessage } from "@witcode/shared";

export type WitCodeProtocolTransportKind = "stdio" | "websocket" | "memory";

export interface WitCodeProtocolTransportClosedEvent {
  code?: number | null;
  signal?: NodeJS.Signals | null;
  reason?: string;
}

export interface WitCodeProtocolTransport extends IDisposable {
  readonly kind: WitCodeProtocolTransportKind;
  readonly onMessage: Event<WitCodeProtocolMessage>;
  readonly onClose: Event<WitCodeProtocolTransportClosedEvent>;
  send(message: WitCodeProtocolMessage): Promise<void>;
  disposeAndWait?(options?: { deadlineAtMs?: number }): Promise<void>;
}
