/**
 * Shared sanitizer for shell diagnostic / failure messages (shown in the feedback banner
 * and copied to the clipboard).
 *
 * It strips control characters, applies best-effort redaction for locally sensitive content
 * (absolute paths including spaced/quoted paths, URL credentials/query tokens,
 * Authorization/key/token patterns, bare JWTs) and truncates by Unicode code point so
 * surrogate pairs are never split.
 */
export const MAX_DIAGNOSTIC_MESSAGE_LENGTH = 500;

const REDACTED = "<redacted>";
const PATH_PLACEHOLDER = "<path>";

// Path building blocks. A directory component may contain spaces (`Program Files`,
// `Alice Smith`) and ends at a path separator. The final component keeps additional
// space-separated words only when they form a file name with an extension, so ordinary
// prose after a path is not swallowed. Colon is excluded from path components so two paths
// or a path and a URL on the same line are not merged.
const WIN_COMPONENT = String.raw`[^\\/:*?"<>|\r\n]+`;
const WIN_FINAL_TOKEN = String.raw`[^\\/:*?"<>|\s]+`;
const WIN_FINAL_EXT = String.raw`(?:${WIN_FINAL_TOKEN}[ \t]+)*[^\\/:*?"<>|\s]*\.[A-Za-z0-9]{1,16}`;
const WIN_FINAL = String.raw`(?:${WIN_FINAL_EXT}|${WIN_FINAL_TOKEN})`;
const WIN_TAIL = String.raw`(?:${WIN_COMPONENT}[\\/])*(?:${WIN_FINAL})?[\\/]?`;

const MIXED_COMPONENT = String.raw`[^\\/:"'<>|\r\n]+`;
const MIXED_FINAL_TOKEN = String.raw`[^\\/:"'<>|\s]+`;
const MIXED_FINAL_EXT = String.raw`(?:${MIXED_FINAL_TOKEN}[ \t]+)*[^\\/:"'<>|\s]*\.[A-Za-z0-9]{1,16}`;
const MIXED_FINAL = String.raw`(?:${MIXED_FINAL_EXT}|${MIXED_FINAL_TOKEN})`;
const MIXED_TAIL = String.raw`(?:${MIXED_COMPONENT}[\\/])*(?:${MIXED_FINAL})?[\\/]?`;
const MIXED_TAIL_REQUIRED = String.raw`(?:(?:${MIXED_COMPONENT}[\\/])+(?:${MIXED_FINAL})?[\\/]?|${MIXED_FINAL}[\\/]?)`;

const UNIX_COMPONENT = String.raw`[^/\\:"'<>|\r\n]+`;
const UNIX_FINAL_TOKEN = String.raw`[^/\\:"'<>|\s]+`;
const UNIX_FINAL_EXT = String.raw`(?:${UNIX_FINAL_TOKEN}[ \t]+)*[^/\\:"'<>|\s]*\.[A-Za-z0-9]{1,16}`;
const UNIX_FINAL = String.raw`(?:${UNIX_FINAL_EXT}|${UNIX_FINAL_TOKEN})`;
const UNIX_TAIL = String.raw`(?:(?:${UNIX_COMPONENT}/)+(?:${UNIX_FINAL})?/?|${UNIX_FINAL}/?)`;

const QUOTED_PATH_PATTERN = new RegExp(
  String.raw`(["'])((?:[A-Za-z]:[\\/]|\\\\|\/|~[\\/])[^"'\r\n]*)\1`,
  "g",
);
const FILE_URL_PATTERN = new RegExp(String.raw`\b(file:)(\/{1,3})${MIXED_TAIL_REQUIRED}`, "gi");
const WINDOWS_DRIVE_PATH_PATTERN = new RegExp(
  String.raw`(^|[^A-Za-z0-9+.-])[A-Za-z]:[\\/]${WIN_TAIL}`,
  "g",
);
const WINDOWS_UNC_PATH_PATTERN = new RegExp(
  String.raw`(^|[^A-Za-z0-9+.-])\\\\${WIN_TAIL}`,
  "g",
);
const TILDE_PATH_PATTERN = new RegExp(
  String.raw`(^|[^A-Za-z0-9+.-])~[\\/]${MIXED_TAIL}`,
  "g",
);
const UNIX_ABSOLUTE_PATH_PATTERN = new RegExp(
  String.raw`(^|[^A-Za-z0-9+.:\\/-])\/${UNIX_TAIL}`,
  "g",
);

function redactSensitiveText(input: string): string {
  let text = input;

  // URL userinfo: scheme://user:pass@host -> scheme://<redacted>@host.
  text = text.replace(/\b([a-z][a-z0-9+.-]*:\/\/)[^/\s@]+@/gi, `$1${REDACTED}@`);

  // Sensitive URL query / fragment parameters (token, key, signature, ...).
  text = text.replace(
    /([?&#](?:access[_-]?token|refresh[_-]?token|id[_-]?token|token|api[_-]?key|apikey|key|secret|password|passwd|pwd|auth|authorization|signature|sig|session|sessionid|code)=)[^&#\s"'<>]+/gi,
    `$1${REDACTED}`,
  );

  // Authorization headers and Bearer/Basic credentials.
  text = text.replace(
    /\b(authorization)(\s*[:=]\s*)(?:bearer\s+|basic\s+)?[^\s,;&]+/gi,
    `$1$2${REDACTED}`,
  );
  // Do not swallow ordinary prose such as "Basic authentication required": a credential
  // must follow immediately and must not be a common protocol word.
  text = text.replace(
    /\b(bearer|basic)[ \t]+(?!(?:authentication|authorization|auth|credentials?|required|token|tokens|scheme|prefix|header)\b)[A-Za-z0-9._~+/=-]{4,}/gi,
    `$1 ${REDACTED}`,
  );

  // key=value / key: value / JSON-ish secret fields.
  text = text.replace(
    /\b(access[_-]?token|refresh[_-]?token|id[_-]?token|api[_-]?key|apikey|key|token|secret|password|passwd|pwd|authorization|client[_-]?secret|private[_-]?key)(["']?\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;&)}]+)/gi,
    `$1$2${REDACTED}`,
  );

  // Common provider token prefixes (GitHub, OpenAI/Sk, Slack).
  text = text.replace(
    /\b(?:sk|ghp|gho|ghu|ghs|ghr|github_pat|xox[abprs])[-_][A-Za-z0-9_-]{8,}\b/g,
    REDACTED,
  );

  // Bare JWTs: three dot-separated base64url segments; the header always starts with eyJ.
  text = text.replace(/\beyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*=*/g, REDACTED);

  // Quoted absolute paths (drive, UNC, POSIX, tilde) may contain spaces.
  text = text.replace(QUOTED_PATH_PATTERN, `$1${PATH_PLACEHOLDER}$1`);

  // Windows drive paths, including spaced directories/final names (C:\Program Files\...).
  text = text.replace(WINDOWS_DRIVE_PATH_PATTERN, `$1${PATH_PLACEHOLDER}`);

  // Windows UNC paths (\\server\share\...), including spaced components.
  text = text.replace(WINDOWS_UNC_PATH_PATTERN, `$1${PATH_PLACEHOLDER}`);

  // file: URLs carry local paths (file:///Users/..., file:///C:/...); drive-letter paths were
  // already redacted above, and MIXED excludes ':' so separate URLs are not merged.
  text = text.replace(FILE_URL_PATTERN, `$1$2${PATH_PLACEHOLDER}`);

  // Tilde home paths (~/foo, ~\foo).
  text = text.replace(TILDE_PATH_PATTERN, `$1${PATH_PLACEHOLDER}`);

  // Unix absolute paths (/Users/Alice Smith/..., /work/..., /data/...), but not URL path
  // segments such as https://host/home/x or ratios such as a/b or 1/2.
  text = text.replace(UNIX_ABSOLUTE_PATH_PATTERN, `$1${PATH_PLACEHOLDER}`);

  return text;
}

export function sanitizeDiagnosticMessage(
  raw: string,
  maxLength = MAX_DIAGNOSTIC_MESSAGE_LENGTH,
): string {
  const limit = Number.isFinite(maxLength) ? Math.max(0, Math.floor(maxLength)) : 0;
  const cleaned = raw
    .replace(/[\u0000-\u001f\u007f]+/g, " ")
    .trim();
  const redacted = redactSensitiveText(cleaned);
  const codePoints = Array.from(redacted);
  if (codePoints.length <= limit) return redacted;
  return `${codePoints.slice(0, limit).join("")}…`;
}
