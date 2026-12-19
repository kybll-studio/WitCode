import { describe, expect, it } from "vitest";
import type { AppSettings } from "@witcode/shared";
import {
  buildWebSearchEndpointPatch,
  normalizeHttpProxyNoProxyDraft,
  readWebSearchEndpoint,
  validateHttpProxy,
  validateHttpProxyCaCertPath,
  validateHttpProxyNoProxy,
  validateWebSearchEndpoint,
  WEB_SEARCH_ENDPOINT_MAX_CHARS,
} from "./settingsFieldValidation.js";

describe("validateWebSearchEndpoint", () => {
  it("treats blank input as clearing the setting", () => {
    expect(validateWebSearchEndpoint("")).toBeNull();
    expect(validateWebSearchEndpoint("   ")).toBeNull();
  });

  it("accepts trimmed http/https URLs with paths and queries", () => {
    expect(validateWebSearchEndpoint("https://search.example.com/api/search?type=web")).toBeNull();
    expect(validateWebSearchEndpoint("  http://127.0.0.1:8080/search  ")).toBeNull();
    expect(validateWebSearchEndpoint("https://[::1]:8443/v1/search")).toBeNull();
  });

  it("rejects invalid syntax, schemes, credentials, control chars and overlong values", () => {
    expect(validateWebSearchEndpoint("not a url")).toBe(
      "settings.webSearchEndpointError.invalidUrl",
    );
    expect(validateWebSearchEndpoint("http://")).toBe(
      "settings.webSearchEndpointError.invalidUrl",
    );
    expect(validateWebSearchEndpoint("ftp://search.example.com")).toBe(
      "settings.webSearchEndpointError.invalidScheme",
    );
    expect(validateWebSearchEndpoint("file:///etc/passwd")).toBe(
      "settings.webSearchEndpointError.invalidScheme",
    );
    expect(validateWebSearchEndpoint("https://user:pass@search.example.com")).toBe(
      "settings.webSearchEndpointError.credentials",
    );
    expect(validateWebSearchEndpoint("https://user@search.example.com")).toBe(
      "settings.webSearchEndpointError.credentials",
    );
    expect(validateWebSearchEndpoint("https://search.example.com/\u0000")).toBe(
      "settings.webSearchEndpointError.controlChars",
    );
    const tooLong = `https://search.example.com/${"a".repeat(WEB_SEARCH_ENDPOINT_MAX_CHARS)}`;
    expect(validateWebSearchEndpoint(tooLong)).toBe(
      "settings.webSearchEndpointError.tooLong",
    );
  });
});

describe("validateHttpProxy", () => {
  it("treats blank input as clearing the proxy and defaults missing scheme to http", () => {
    expect(validateHttpProxy("")).toBeNull();
    expect(validateHttpProxy("   ")).toBeNull();
    expect(validateHttpProxy("127.0.0.1:7890")).toBeNull();
    expect(validateHttpProxy("user:pass@127.0.0.1:7890")).toBeNull();
    expect(validateHttpProxy("http://127.0.0.1:7890")).toBeNull();
    expect(validateHttpProxy("https://proxy.example.com:8443/")).toBeNull();
    expect(validateHttpProxy("socks4://127.0.0.1:1080")).toBeNull();
    expect(validateHttpProxy("socks4a://proxy.example.com:1080")).toBeNull();
    expect(validateHttpProxy("socks5://user:pass@127.0.0.1:1080")).toBeNull();
    expect(validateHttpProxy("socks5h://[::1]:1080")).toBeNull();
  });

  it("rejects invalid URLs, unsupported schemes, paths, queries and fragments", () => {
    expect(validateHttpProxy("http://")).toBe("settings.httpProxyError.invalidUrl");
    expect(validateHttpProxy("http://host:notaport")).toBe("settings.httpProxyError.invalidUrl");
    expect(validateHttpProxy("http://127.0.0.1:65536")).toBe("settings.httpProxyError.invalidUrl");
    expect(validateHttpProxy("ftp://proxy.example.com")).toBe(
      "settings.httpProxyError.unsupportedScheme",
    );
    expect(validateHttpProxy("socks://proxy.example.com")).toBe(
      "settings.httpProxyError.unsupportedScheme",
    );
    expect(validateHttpProxy("http://proxy.example.com/path")).toBe(
      "settings.httpProxyError.hasPathOrQuery",
    );
    expect(validateHttpProxy("http://proxy.example.com?x=1")).toBe(
      "settings.httpProxyError.hasPathOrQuery",
    );
    expect(validateHttpProxy("http://proxy.example.com#frag")).toBe(
      "settings.httpProxyError.hasPathOrQuery",
    );
    expect(validateHttpProxy("socks5://proxy.example.com/pa")).toBe(
      "settings.httpProxyError.hasPathOrQuery",
    );
    expect(validateHttpProxy("http://proxy.example.com\u0007")).toBe(
      "settings.httpProxyError.invalidUrl",
    );
  });
});

describe("normalizeHttpProxyNoProxyDraft & validateHttpProxyNoProxy", () => {
  it("normalizes comma and whitespace separators", () => {
    expect(normalizeHttpProxyNoProxyDraft(" localhost ,  127.0.0.1  .example.com ")).toBe(
      "localhost,127.0.0.1,.example.com",
    );
    expect(normalizeHttpProxyNoProxyDraft(" , , ")).toBe("");
  });

  it("accepts wildcard, domains, IPs, CIDR ranges and host:port entries", () => {
    for (const value of [
      "",
      "   ",
      "*",
      "localhost,127.0.0.1,::1",
      ".example.com,*.corp.com,example.org",
      "10.0.0.0/8,192.168.1.0/24,2001:db8::/32,::1/128",
      "127.0.0.1:8080,[::1]:8443,api.internal:443,[::1]",
      "foo-bar.local",
      // 与 Rust parse_no_proxy_token 一致：非合法 IPv4 字面量按域名后缀接受。
      "01.2.3.4",
    ]) {
      expect(validateHttpProxyNoProxy(value)).toBeNull();
    }
  });

  it("rejects malformed entries", () => {
    for (const value of [
      "http://example.com",
      "example.com/path",
      "10.0.0.0/33",
      "2001:db8::/129",
      "10.0.0.0/8:80",
      "[::1",
      "[::1]x",
      "127.0.0.1:0",
      "127.0.0.1:99999",
      "host:abc",
      "host:",
      ".example.com.",
      "a..b.com",
      "foo*bar.com",
      "user@example.com",
      "bad:host:port",
      ":8080",
      "a/b",
    ]) {
      expect(validateHttpProxyNoProxy(value)).toBe("settings.httpProxyNoProxyError.invalid");
    }
  });
});

describe("validateHttpProxyCaCertPath", () => {
  it("allows blank and normal paths and rejects control characters", () => {
    expect(validateHttpProxyCaCertPath("")).toBeNull();
    expect(validateHttpProxyCaCertPath("  C:\\certs\\root-ca.pem ")).toBeNull();
    expect(validateHttpProxyCaCertPath("~/certs/root-ca.pem")).toBeNull();
    expect(validateHttpProxyCaCertPath("C:\\certs\\bad\u0000.pem")).toBe(
      "settings.httpProxyCaCertPathError.invalid",
    );
  });
});

describe("webSearchEndpoint setting accessors", () => {
  it("reads missing or non-string values as empty", () => {
    expect(readWebSearchEndpoint(null)).toBe("");
    expect(readWebSearchEndpoint({} as AppSettings)).toBe("");
    expect(
      readWebSearchEndpoint({
        webSearchEndpoint: "https://search.example.com",
      } as unknown as AppSettings),
    ).toBe("https://search.example.com");
    expect(
      readWebSearchEndpoint({ webSearchEndpoint: 42 } as unknown as AppSettings),
    ).toBe("");
  });

  it("builds a trimmed patch and preserves empty string to clear the key", () => {
    expect(buildWebSearchEndpointPatch("  https://search.example.com/a  ")).toEqual({
      webSearchEndpoint: "https://search.example.com/a",
    });
    expect(buildWebSearchEndpointPatch("")).toEqual({ webSearchEndpoint: "" });
  });
});
