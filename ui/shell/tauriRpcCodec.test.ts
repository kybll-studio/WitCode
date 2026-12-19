import { describe, expect, it } from "vitest";
import {
  decodeBase64,
  encodeBase64,
  parsePlatformEventPayload,
  parseRpcFramePayload,
} from "./tauriRpcCodec.js";

describe("tauriRpcCodec base64", () => {
  it("round-trips arbitrary bytes without unicode conversion", () => {
    const bytes = new Uint8Array(256);
    for (let index = 0; index < bytes.length; index += 1) bytes[index] = index;
    const encoded = encodeBase64(bytes);
    expect(decodeBase64(encoded)).toEqual(bytes);
  });

  it("matches standard padded base64 vectors", () => {
    const vectors: Array<[string, string]> = [
      ["", ""],
      ["f", "Zg=="],
      ["fo", "Zm8="],
      ["foo", "Zm9v"],
      ["foob", "Zm9vYg=="],
      ["fooba", "Zm9vYmE="],
      ["foobar", "Zm9vYmFy"],
    ];
    for (const [text, expected] of vectors) {
      const bytes = new TextEncoder().encode(text);
      expect(encodeBase64(bytes)).toBe(expected);
      expect(new TextDecoder().decode(decodeBase64(expected))).toBe(text);
    }
  });

  it("round-trips empty and short payloads", () => {
    for (const length of [0, 1, 2, 3, 4, 17]) {
      const bytes = Uint8Array.from({ length }, (_, index) => (index * 37) & 0xff);
      expect(decodeBase64(encodeBase64(bytes))).toEqual(bytes);
    }
    expect(encodeBase64(new Uint8Array([104, 105]))).toBe("aGk=");
    expect(decodeBase64("aGk=")).toEqual(new Uint8Array([104, 105]));
  });

  it("round-trips a Uint8Array view with a non-zero byteOffset", () => {
    const backing = Uint8Array.from([9, 8, 7, 1, 2, 3, 4, 6, 5]);
    const view = backing.subarray(3, 7);
    expect(encodeBase64(view)).toBe(encodeBase64(new Uint8Array([1, 2, 3, 4])));
    expect(decodeBase64(encodeBase64(view))).toEqual(new Uint8Array([1, 2, 3, 4]));
  });

  it("handles large frames without overflowing the call stack", () => {
    const bytes = new Uint8Array(2 * 1024 * 1024);
    for (let index = 0; index < bytes.length; index += 1) bytes[index] = (index * 31) & 0xff;
    const encoded = encodeBase64(bytes);
    expect(encoded.length).toBe(Math.ceil(bytes.length / 3) * 4);
    const decoded = decodeBase64(encoded);
    expect(decoded.length).toBe(bytes.length);
    for (const index of [0, 1, 2, 8191, 8192, 8193, 1_000_000, bytes.length - 2, bytes.length - 1]) {
      expect(decoded[index]).toBe(bytes[index]);
    }
    let mismatches = 0;
    for (let index = 0; index < bytes.length; index += 1) {
      if (decoded[index] !== bytes[index]) mismatches += 1;
    }
    expect(mismatches).toBe(0);
  });

  it("rejects malformed frame text", () => {
    expect(() => decodeBase64("aGk*")).toThrow(/bad character/);
    expect(() => decodeBase64("aG.k")).toThrow(/bad character/);
    expect(() => decodeBase64("aGk ")).toThrow(/bad character/);
    expect(() => decodeBase64("aGk=\n")).toThrow(/Invalid base64 frame/);
    expect(() => decodeBase64("a")).toThrow(/invalid length/);
    expect(() => decodeBase64("abcde")).toThrow(/invalid length/);
    expect(() => decodeBase64("aGk=")).not.toThrow();
    expect(() => decodeBase64("aGk")).not.toThrow();
    expect(() => decodeBase64("aG")).toThrow(/trailing bits/);
  });

  it("rejects invalid padding and non-canonical trailing bits like Rust STANDARD", () => {
    for (const bad of ["=", "==", "===", "====", "A===", "=AAA", "AA=A", "AAA==", "AAAA=", "aGk==", "aGk= ="]) {
      expect(() => decodeBase64(bad), bad).toThrow(/Invalid base64 frame/);
    }
    // Valid canonical padded/unpadded forms.
    expect(decodeBase64("AA==")).toEqual(new Uint8Array([0]));
    expect(decodeBase64("AAA=")).toEqual(new Uint8Array([0, 0]));
    expect(decodeBase64("AA")).toEqual(new Uint8Array([0]));
    // Non-zero trailing bits change the decoded value / are rejected by Rust STANDARD.
    expect(() => decodeBase64("AB==")).toThrow(/trailing bits/);
    expect(() => decodeBase64("aGl=")).toThrow(/trailing bits/);
    expect(() => decodeBase64("aGk=")).not.toThrow();
  });

  it("rejects non-string decode and non-Uint8Array encode inputs", () => {
    expect(() => decodeBase64(null as unknown as string)).toThrow(/expected string/);
    expect(() => decodeBase64(123 as unknown as string)).toThrow(/expected string/);
    expect(() => encodeBase64("abc" as unknown as Uint8Array)).toThrow(/expected Uint8Array/);
  });
});

describe("tauriRpcCodec payload parsing", () => {
  it("accepts valid rpc frame payloads and rejects malformed ones", () => {
    expect(parseRpcFramePayload({ connectionId: "c1", frame: "aGk=" })).toEqual({
      connectionId: "c1",
      frame: "aGk=",
    });
    expect(parseRpcFramePayload(null)).toBeNull();
    expect(parseRpcFramePayload([])).toBeNull();
    expect(parseRpcFramePayload("c1")).toBeNull();
    expect(parseRpcFramePayload({ connectionId: 1, frame: "aGk=" })).toBeNull();
    expect(parseRpcFramePayload({ connectionId: "c1" })).toBeNull();
    expect(parseRpcFramePayload({ connectionId: "c1", frame: 3 })).toBeNull();
    expect(parseRpcFramePayload({ connectionId: "", frame: "aGk=" })).toBeNull();
    expect(parseRpcFramePayload({ connectionId: "c1", frame: "" })).toBeNull();
  });

  it("accepts valid platform event payloads and rejects malformed ones", () => {
    expect(parsePlatformEventPayload({ subscriptionId: "s1", payload: { ok: true } })).toEqual({
      subscriptionId: "s1",
      payload: { ok: true },
    });
    expect(parsePlatformEventPayload({ subscriptionId: "s1", payload: null })).toEqual({
      subscriptionId: "s1",
      payload: null,
    });
    expect(parsePlatformEventPayload({ event: "x" })).toBeNull();
    expect(parsePlatformEventPayload(null)).toBeNull();
    expect(parsePlatformEventPayload([])).toBeNull();
    expect(parsePlatformEventPayload({ subscriptionId: "", payload: null })).toBeNull();
    expect(parsePlatformEventPayload({ subscriptionId: 1, payload: null })).toBeNull();
  });
});
