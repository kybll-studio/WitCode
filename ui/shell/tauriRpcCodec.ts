/**
 * Pure frame codec helpers for the Tauri RPC transport.
 *
 * The Rust side carries `@witcode/rpc` VSBuffer frames as base64 strings over Tauri
 * commands/events. These helpers only deal with bytes (UTF-8 is irrelevant at this
 * layer) and never use spread/apply on the full payload, so multi-megabyte frames
 * cannot overflow the JS call stack.
 */

const BASE64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

const BASE64_LOOKUP = (() => {
  const table = new Int16Array(128).fill(-1);
  for (let index = 0; index < BASE64_ALPHABET.length; index += 1) {
    table[BASE64_ALPHABET.charCodeAt(index)] = index;
  }
  return table;
})();

export interface RpcFramePayload {
  connectionId: string;
  frame: string;
}

export interface PlatformEventPayload {
  subscriptionId: string;
  payload: unknown;
}

export function encodeBase64(bytes: Uint8Array): string {
  if (!(bytes instanceof Uint8Array)) {
    throw new Error("Invalid binary frame: expected Uint8Array");
  }
  const parts: string[] = [];
  let chunk = "";
  const length = bytes.length;
  for (let index = 0; index < length; index += 3) {
    const b0 = bytes[index]!;
    const b1 = index + 1 < length ? bytes[index + 1]! : 0;
    const b2 = index + 2 < length ? bytes[index + 2]! : 0;
    const triple = (b0 << 16) | (b1 << 8) | b2;
    chunk +=
      BASE64_ALPHABET[(triple >>> 18) & 63]! +
      BASE64_ALPHABET[(triple >>> 12) & 63]! +
      (index + 1 < length ? BASE64_ALPHABET[(triple >>> 6) & 63]! : "=") +
      (index + 2 < length ? BASE64_ALPHABET[triple & 63]! : "=");
    if (chunk.length >= 8192) {
      parts.push(chunk);
      chunk = "";
    }
  }
  if (chunk.length > 0) parts.push(chunk);
  return parts.join("");
}

export function decodeBase64(frame: string): Uint8Array {
  if (typeof frame !== "string") {
    throw new Error("Invalid base64 frame: expected string");
  }
  let end = frame.length;
  let padding = 0;
  while (padding < 2 && end > 0 && frame.charCodeAt(end - 1) === 61) {
    padding += 1;
    end -= 1;
  }
  if (padding > 0 && frame.length % 4 !== 0) {
    throw new Error("Invalid base64 frame: malformed padding");
  }
  const remainder = end % 4;
  if (remainder === 1) {
    throw new Error("Invalid base64 frame: invalid length");
  }
  if (padding > 0) {
    // Canonical standard base64: '=' only completes the final 4-character block.
    const expectedPadding = remainder === 0 ? 0 : 4 - remainder;
    if (padding !== expectedPadding) {
      throw new Error("Invalid base64 frame: malformed padding");
    }
  }
  const output = new Uint8Array(Math.floor((end * 6) / 8));
  let outputIndex = 0;
  let accumulator = 0;
  let bits = 0;
  for (let index = 0; index < end; index += 1) {
    const code = frame.charCodeAt(index);
    const value = code < 128 ? BASE64_LOOKUP[code]! : -1;
    if (value < 0) {
      throw new Error(`Invalid base64 frame: bad character at offset ${index}`);
    }
    accumulator = (accumulator << 6) | value;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      output[outputIndex] = (accumulator >> bits) & 0xff;
      outputIndex += 1;
    }
  }
  if (bits > 0 && (accumulator & ((1 << bits) - 1)) !== 0) {
    // Rust's STANDARD decoder rejects non-zero trailing bits; mirror that strictness so
    // malformed frames are not silently accepted as different bytes.
    throw new Error("Invalid base64 frame: invalid trailing bits");
  }
  return output;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseRpcFramePayload(value: unknown): RpcFramePayload | null {
  if (!isRecord(value)) return null;
  const connectionId = value.connectionId;
  const frame = value.frame;
  if (typeof connectionId !== "string" || connectionId.length === 0) return null;
  if (typeof frame !== "string" || frame.length === 0) return null;
  return { connectionId, frame };
}

export function parsePlatformEventPayload(value: unknown): PlatformEventPayload | null {
  if (!isRecord(value)) return null;
  const subscriptionId = value.subscriptionId;
  if (typeof subscriptionId !== "string" || subscriptionId.length === 0) return null;
  return { subscriptionId, payload: value.payload };
}
