import { describe, expect, it } from "vitest";
import { MAX_DIAGNOSTIC_MESSAGE_LENGTH, sanitizeDiagnosticMessage } from "./diagnosticSanitize.js";

describe("sanitizeDiagnosticMessage path coverage", () => {
  it("redacts Windows paths with spaces (including file names with extensions)", () => {
    const spacedDirs = sanitizeDiagnosticMessage(
      "open C:\\Program Files\\Alice Smith\\secret.txt failed",
    );
    expect(spacedDirs).toBe("open <path> failed");
    expect(spacedDirs).not.toContain("Program Files");
    expect(spacedDirs).not.toContain("Alice");
    expect(spacedDirs).not.toContain("secret.txt");

    const spacedFile = sanitizeDiagnosticMessage(
      "copy C:\\Users\\Alice Smith\\My Secret.txt failed",
    );
    expect(spacedFile).toBe("copy <path> failed");
    expect(spacedFile).not.toContain("Secret.txt");

    const quoted = sanitizeDiagnosticMessage(
      'open "C:\\Program Files\\Alice Smith\\my notes.txt" failed',
    );
    expect(quoted).toBe('open "<path>" failed');
    expect(quoted).not.toContain("Alice");

    const forwardSlashes = sanitizeDiagnosticMessage(
      "open C:/Program Files/Alice Smith/secret.txt failed",
    );
    expect(forwardSlashes).toBe("open <path> failed");

    const unc = sanitizeDiagnosticMessage(
      "open \\\\fileserver\\My Share\\secret file.txt failed",
    );
    expect(unc).toBe("open <path> failed");
    expect(unc).not.toContain("fileserver");
    expect(unc).not.toContain("Share");
  });

  it("redacts /Users paths with spaces and quoted Unix paths", () => {
    const spaced = sanitizeDiagnosticMessage("path /Users/Alice Smith/private.key missing");
    expect(spaced).toBe("path <path> missing");
    expect(spaced).not.toContain("Alice");
    expect(spaced).not.toContain("private.key");

    const quoted = sanitizeDiagnosticMessage(
      'cannot read "/Users/Alice Smith/My Documents/my file.txt"',
    );
    expect(quoted).toBe('cannot read "<path>"');
    expect(quoted).not.toContain("Alice");
    expect(quoted).not.toContain("My Documents");

    const tilde = sanitizeDiagnosticMessage("open ~/My Documents/notes.txt failed");
    expect(tilde).toBe("open <path> failed");
    expect(tilde).not.toContain("My Documents");
    expect(tilde).not.toContain("notes.txt");
  });

  it("redacts Unix absolute paths outside the old whitelist", () => {
    const work = sanitizeDiagnosticMessage("ssh /work/project/secret.pem refused");
    expect(work).toBe("ssh <path> refused");
    expect(work).not.toContain("project");
    expect(work).not.toContain("secret.pem");

    const data = sanitizeDiagnosticMessage("cannot open /data/acme/customers.sqlite");
    expect(data).toBe("cannot open <path>");
    expect(data).not.toContain("acme");

    const build = sanitizeDiagnosticMessage("write failed: (/build/output/app.bin)");
    expect(build).toContain("<path>");
    expect(build).not.toContain("output");
    expect(build).not.toContain("app.bin");

    const fileUrl = sanitizeDiagnosticMessage(
      "blocked file:///Users/Alice Smith/private.txt and file:///C:/Program Files/x.txt",
    );
    expect(fileUrl).toBe("blocked file:///<path> and file:///<path>");
    expect(fileUrl).not.toContain("Alice");
    expect(fileUrl).not.toContain("Program Files");
  });

  it("redacts bare JWTs (three base64url segments)", () => {
    const jwt =
      "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkFsaWNlIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    const message = sanitizeDiagnosticMessage(`request failed with ${jwt} status 401`);
    expect(message).toBe("request failed with <redacted> status 401");
    expect(message).not.toContain("eyJ");
    expect(message).not.toContain("SflKxw");
  });

  it("preserves URLs, ratios and prose that merely start with a slash-like token", () => {
    expect(
      sanitizeDiagnosticMessage("GET https://example.test/home/alice?x=1 returned 200"),
    ).toBe("GET https://example.test/home/alice?x=1 returned 200");
    expect(sanitizeDiagnosticMessage("proxy http://host:8080/work/x failed")).toBe(
      "proxy http://host:8080/work/x failed",
    );
    expect(sanitizeDiagnosticMessage("ratio 1/2 and path a/b and 10 / 2")).toBe(
      "ratio 1/2 and path a/b and 10 / 2",
    );
    expect(sanitizeDiagnosticMessage("stats / counts")).toBe("stats / counts");
  });

  it("keeps ordinary Basic/Bearer prose while still redacting credentials", () => {
    expect(sanitizeDiagnosticMessage("Basic authentication required")).toBe(
      "Basic authentication required",
    );
    expect(sanitizeDiagnosticMessage("Basic auth required")).toBe("Basic auth required");
    expect(sanitizeDiagnosticMessage("Bearer token missing")).toBe("Bearer token missing");
    expect(sanitizeDiagnosticMessage("Basic dXNlcjpwYXNz")).toBe("Basic <redacted>");
    expect(sanitizeDiagnosticMessage("Bearer zzzzzzzz")).toBe("Bearer <redacted>");
  });

  it("keeps existing redaction behavior and truncation", () => {
    const message = sanitizeDiagnosticMessage(
      "failed C:\\Users\\alice\\note.md https://bob:hunter2@host.test/a?access_token=sekret&x=1 " +
        "Authorization: Bearer eyJabc.def api_key=super-secret sk-abcdefghijklmnop and Bearer zzzzzzzz",
    );
    expect(message).toContain("failed <path>");
    expect(message).not.toContain("alice");
    expect(message).not.toContain("note.md");
    expect(message).toContain("https://<redacted>@host.test/a?access_token=<redacted>&x=1");
    expect(message).not.toContain("bob");
    expect(message).not.toContain("hunter2");
    expect(message).not.toContain("sekret");
    expect(message).toContain("Authorization: <redacted>");
    expect(message).not.toContain("eyJabc.def");
    expect(message).toContain("api_key=<redacted>");
    expect(message).not.toContain("super-secret");
    expect(message).not.toContain("sk-abcdefghijklmnop");
    expect(message).toContain("Bearer <redacted>");

    const long = sanitizeDiagnosticMessage("x".repeat(MAX_DIAGNOSTIC_MESSAGE_LENGTH + 10));
    expect(long.endsWith("…")).toBe(true);
    expect(Array.from(long)).toHaveLength(MAX_DIAGNOSTIC_MESSAGE_LENGTH + 1);
  });
});
