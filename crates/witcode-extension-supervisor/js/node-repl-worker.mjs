// Embedded Node.js REPL worker for `witcode-extension-supervisor::repl`.
//
// Zero-dependency ESM script spoken to by the Rust `NodeReplManager` over
// newline-delimited JSON-RPC 2.0 on stdin/stdout:
//   - `repl/eval`    { code, timeoutMs, workingDirectory, logsMaxBytes,
//                      resultMaxBytes, imagesMaxBytes, maxImages,
//                      responseMetaMaxBytes }
//   - `repl/dispose` {}
//
// The user code executes inside a persistent `node:vm` context. Plain scripts
// run directly in the context at the top level so top-level `const`/`let`/
// `var`/`function`/`class` bindings live in the context's global lexical
// environment (and redeclaring a lexical binding throws `SyntaxError`), while
// code that requires async-function syntax (top-level `await`, top-level
// `return`) falls back to an async IIFE wrapper. Stdout is reserved for
// protocol frames; all console / process.stdout writes from user code are
// routed into the per-call logs buffer.
//
// Security boundary: `node:vm` is NOT a security sandbox. It only isolates the
// REPL's global bindings so a kernel reset can clear them. Evaluated code runs
// with this worker process's user privileges and can load any Node built-in via
// `require`/`importModule` (`fs`, `child_process`, `net`, ...), reach host-realm
// objects exposed in the context, mutate main-realm prototypes, or bypass the
// stdout protocol guard by writing directly to fd 1 (`fs.writeSync(1, ...)`).
// The guarded `process` facade below is a best-effort protocol/stream guard,
// not a capability boundary.

import vm from 'node:vm';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';
import { formatWithOptions, inspect } from 'node:util';

const KERNEL_RESET_NOTE =
  'kernel reset, all previous bindings were cleared; reinitialize browser/tab bindings before rerunning';
const RESULT_TRUNCATED_MARKER = '\n[output truncated]';
const ERROR_FIELD_TRUNCATION_MARKER = '\n[truncated]';
const MAX_ERROR_NAME_BYTES = 256;
const MAX_ERROR_MESSAGE_BYTES = 16 * 1024;
const MAX_ERROR_STACK_BYTES = 16 * 1024;
const MAX_MIME_TYPE_BYTES = 128;
const ALLOWED_IMAGE_MIME_TYPES = new Set([
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
  'image/bmp',
  'image/avif',
]);
const DEFAULT_LOGS_MAX_BYTES = 64 * 1024;
const DEFAULT_RESULT_MAX_BYTES = 64 * 1024;
const DEFAULT_IMAGES_MAX_BYTES = 4 * 1024 * 1024;
const DEFAULT_MAX_IMAGES = 8;
const DEFAULT_RESPONSE_META_MAX_BYTES = 64 * 1024;
const DEFAULT_TIMEOUT_MS = 30_000;
const ASYNC_TIMEOUT_MARKER = Symbol('witcode.asyncTimeout');
const VM_TIMEOUT_STACK_PREFIX = /^Error: Script execution timed out after \d+ms\r?\n\s+at Script\.runInContext \(node:vm:/;
const MAX_PENDING_DIAGNOSTIC_BYTES = 16 * 1024;

const rawStdoutWrite = process.stdout.write.bind(process.stdout);
const rawStderrWrite = process.stderr.write.bind(process.stderr);

// ---------------------------------------------------------------------------
// Limits and per-call output sink
// ---------------------------------------------------------------------------

let limits = {
  logsMaxBytes: DEFAULT_LOGS_MAX_BYTES,
  resultMaxBytes: DEFAULT_RESULT_MAX_BYTES,
  imagesMaxBytes: DEFAULT_IMAGES_MAX_BYTES,
  maxImages: DEFAULT_MAX_IMAGES,
  responseMetaMaxBytes: DEFAULT_RESPONSE_META_MAX_BYTES,
};

let currentCall = null;

function createCallState() {
  return {
    logChunks: [],
    logBytes: 0,
    logsTruncated: false,
    images: [],
    imageBytes: 0,
    imagesTruncated: false,
    responseMeta: undefined,
    structuredResult: undefined,
    metaTruncated: false,
  };
}

function safeString(value) {
  try {
    return String(value);
  } catch {
    return '[unprintable]';
  }
}

function truncateUtf8(text, maxBytes) {
  if (typeof text !== 'string') text = safeString(text);
  const limit = Number.isFinite(maxBytes) && maxBytes > 0 ? Math.floor(maxBytes) : 0;
  if (text.length > limit) {
    // A UTF-8 byte sequence is at least one byte per UTF-16 code unit, so any
    // string longer than the byte budget is guaranteed to need truncation.
    // Slice first so the byte conversion below never allocates more than O(limit).
    text = text.slice(0, limit);
  }
  if (Buffer.byteLength(text, 'utf8') <= limit) return text;
  const buffer = Buffer.from(text, 'utf8');
  let end = Math.min(limit, buffer.length);
  while (end > 0 && (buffer[end] & 0xc0) === 0x80) {
    end -= 1;
  }
  return buffer.subarray(0, end).toString('utf8');
}

function appendLogToCall(call, text) {
  if (!call || call.logsTruncated) return;
  const value = typeof text === 'string' ? text : safeString(text);
  const max = Math.max(0, Math.floor(limits.logsMaxBytes));
  const remaining = Math.max(0, max - call.logBytes);
  if (value.length > remaining) {
    // bytes(value) >= value.length > remaining: truncate without scanning the
    // full input first.
    if (remaining > 0) {
      const prefix = truncateUtf8(value, remaining);
      call.logChunks.push(prefix);
      call.logBytes += Buffer.byteLength(prefix, 'utf8');
      if (call.logBytes > max) call.logBytes = max;
    }
    call.logsTruncated = true;
    return;
  }
  const bytes = Buffer.byteLength(value, 'utf8');
  if (bytes > remaining) {
    if (remaining > 0) {
      const prefix = truncateUtf8(value, remaining);
      call.logChunks.push(prefix);
      call.logBytes += Buffer.byteLength(prefix, 'utf8');
      if (call.logBytes > max) call.logBytes = max;
    }
    call.logsTruncated = true;
    return;
  }
  call.logChunks.push(value);
  call.logBytes += bytes;
}

function appendLog(text) {
  if (currentCall) {
    appendLogToCall(currentCall, text);
    return;
  }
  try {
    rawStderrWrite(typeof text === 'string' ? text : safeString(text));
  } catch {
    // Diagnostics only; never break the worker.
  }
}

// Raw log content only. Truncation flags travel as structured fields on the
// response; Rust appends the `[logs truncated]` / `[images truncated]` /
// `[responseMeta truncated]` markers after its own clamp so the notes never
// compete with the logs byte budget.
function flushCallLogs(call) {
  return call.logChunks.join('');
}

// Asynchronous diagnostics (timer callback errors, unhandled rejections, main
// realm uncaught exceptions) are recorded into the active call's logs. If no
// call is active, they are queued (bounded) and flushed into the next call so
// they are never silently dropped.
const pendingDiagnostics = [];
let pendingDiagnosticBytes = 0;

function queuePendingDiagnostic(text) {
  let value = text;
  const bytes = Buffer.byteLength(value, 'utf8');
  if (bytes > MAX_PENDING_DIAGNOSTIC_BYTES) {
    value = truncateUtf8(value, MAX_PENDING_DIAGNOSTIC_BYTES);
  }
  const valueBytes = Buffer.byteLength(value, 'utf8');
  pendingDiagnostics.push(value);
  pendingDiagnosticBytes += valueBytes;
  while (
    pendingDiagnosticBytes > MAX_PENDING_DIAGNOSTIC_BYTES &&
    pendingDiagnostics.length > 1
  ) {
    const removed = pendingDiagnostics.shift();
    pendingDiagnosticBytes -= Buffer.byteLength(removed, 'utf8');
  }
}

function flushPendingDiagnostics(call) {
  while (pendingDiagnostics.length > 0) {
    const text = pendingDiagnostics.shift();
    pendingDiagnosticBytes -= Buffer.byteLength(text, 'utf8');
    appendLogToCall(call, text);
  }
}

function reportAsyncDiagnostic(prefix, error) {
  let text;
  try {
    const info = normalizeError(error);
    text = `${prefix}${info.name}: ${info.message}\n`;
  } catch {
    text = `${prefix}${safeString(error)}\n`;
  }
  if (currentCall) {
    appendLogToCall(currentCall, text);
    return;
  }
  queuePendingDiagnostic(text);
}

// ---------------------------------------------------------------------------
// Result stringification / error normalization
// ---------------------------------------------------------------------------

function stringifyResult(value) {
  if (value === undefined || value === null) return undefined;
  const type = typeof value;
  if (type === 'string') return value;
  if (type === 'number' || type === 'boolean' || type === 'bigint') {
    return String(value);
  }
  if (type === 'symbol' || type === 'function') {
    return inspect(value, { depth: 4, breakLength: 120 });
  }
  try {
    if (ArrayBuffer.isView(value)) {
      return inspect(value, {
        depth: 4,
        breakLength: 120,
        maxArrayLength: 100,
        maxStringLength: 10_000,
      });
    }
    return inspect(value, {
      depth: 4,
      breakLength: 120,
      maxArrayLength: 200,
      maxStringLength: 10_000,
    });
  } catch {
    return safeString(value);
  }
}

function truncateResultString(text) {
  if (text === undefined) return undefined;
  const max = Math.max(0, Math.floor(limits.resultMaxBytes));
  if (text.length > max) {
    return `${truncateUtf8(text, max)}${RESULT_TRUNCATED_MARKER}`;
  }
  if (Buffer.byteLength(text, 'utf8') <= max) return text;
  return `${truncateUtf8(text, max)}${RESULT_TRUNCATED_MARKER}`;
}

function safeReadProperty(object, key) {
  try {
    return object[key];
  } catch {
    return undefined;
  }
}

function truncateErrorField(text, maxBytes) {
  const value = typeof text === 'string' ? text : safeString(text);
  const limit = Math.max(0, Math.floor(maxBytes));
  if (
    value.endsWith(ERROR_FIELD_TRUNCATION_MARKER) &&
    value.length > ERROR_FIELD_TRUNCATION_MARKER.length
  ) {
    const contentLength = value.length - ERROR_FIELD_TRUNCATION_MARKER.length;
    if (contentLength <= limit) {
      const content = value.slice(0, contentLength);
      if (Buffer.byteLength(content, 'utf8') <= limit) {
        return value;
      }
    }
  }
  if (value.length > limit) {
    return `${truncateUtf8(value, limit)}${ERROR_FIELD_TRUNCATION_MARKER}`;
  }
  if (Buffer.byteLength(value, 'utf8') <= limit) return value;
  return `${truncateUtf8(value, limit)}${ERROR_FIELD_TRUNCATION_MARKER}`;
}

function normalizeError(error) {
  if (error && typeof error === 'object') {
    const rawName = safeReadProperty(error, 'name');
    const rawMessage = safeReadProperty(error, 'message');
    const rawStack = safeReadProperty(error, 'stack');
    const name = typeof rawName === 'string' && rawName.length > 0 ? rawName : 'Error';
    const message = typeof rawMessage === 'string' ? rawMessage : safeString(error);
    const info = {
      name: truncateErrorField(name, MAX_ERROR_NAME_BYTES),
      message: truncateErrorField(message, MAX_ERROR_MESSAGE_BYTES),
    };
    if (typeof rawStack === 'string') {
      info.stack = truncateErrorField(rawStack, MAX_ERROR_STACK_BYTES);
    }
    return info;
  }
  return {
    name: 'Error',
    message: truncateErrorField(safeString(error), MAX_ERROR_MESSAGE_BYTES),
  };
}

function isTimeoutFailure(error) {
  if (!error || (typeof error !== 'object' && typeof error !== 'function')) {
    return false;
  }
  try {
    if (error[ASYNC_TIMEOUT_MARKER] === true) return true;
  } catch {
    // Ignore hostile getters; fall through to the vm timeout check.
  }
  try {
    // V8's vm timeout error is created by the host vm machinery (its stack
    // starts at Script.runInContext in node:vm, not at user source) and uses
    // this native code. User-forged name/message/code values without that
    // source shape are treated as ordinary errors.
    if (error.code !== 'ERR_SCRIPT_EXECUTION_TIMEOUT') return false;
    const stack = error.stack;
    return typeof stack === 'string' && VM_TIMEOUT_STACK_PREFIX.test(stack);
  } catch {
    return false;
  }
}

function exceedsMetaBudget(meta, maxBytes) {
  const stack = [{ value: meta, depth: 0 }];
  const seen = new Set();
  let budget = maxBytes;
  let steps = 0;
  const maxSteps = maxBytes + 1024;
  while (stack.length > 0) {
    steps += 1;
    if (steps > maxSteps) return true;
    const entry = stack.pop();
    if (entry.depth > 64) return true;
    const value = entry.value;
    if (value === null || typeof value === 'boolean') {
      budget -= 4;
    } else if (typeof value === 'number') {
      budget -= 8;
    } else if (typeof value === 'string') {
      if (value.length > budget) return true;
      budget -= Buffer.byteLength(value, 'utf8') + 2;
    } else if (typeof value === 'object') {
      if (seen.has(value)) return true;
      seen.add(value);
      if (Array.isArray(value)) {
        budget -= 2;
        if (value.length > budget) return true;
        for (let i = value.length - 1; i >= 0; i -= 1) {
          stack.push({ value: value[i], depth: entry.depth + 1 });
        }
      } else {
        let keys;
        try {
          keys = Object.keys(value);
        } catch {
          return true;
        }
        budget -= 2;
        if (keys.length > budget) return true;
        for (let i = keys.length - 1; i >= 0; i -= 1) {
          const key = keys[i];
          if (key.length > budget) return true;
          budget -= Buffer.byteLength(key, 'utf8') + 3;
          let child;
          try {
            child = value[key];
          } catch {
            return true;
          }
          stack.push({ value: child, depth: entry.depth + 1 });
        }
      }
    } else if (typeof value === 'bigint') {
      if (String(value).length > budget) return true;
      budget -= 32;
    } else {
      // function / symbol / undefined are omitted by JSON.stringify.
    }
    if (budget < 0) return true;
  }
  return false;
}

function serializeMeta(meta) {
  const max = Math.max(0, Math.floor(limits.responseMetaMaxBytes));
  if (exceedsMetaBudget(meta, max)) return { ok: false };
  try {
    const json = JSON.stringify(meta);
    if (typeof json !== 'string') return { ok: false };
    if (json.length > max || Buffer.byteLength(json, 'utf8') > max) {
      return { ok: false };
    }
    return { ok: true, value: JSON.parse(json) };
  } catch {
    return { ok: false };
  }
}

function finalizeCall(call, { result, error, kernelReset }) {
  const out = { logs: '', kernelReset: Boolean(kernelReset) };
  if (error !== undefined) out.error = normalizeError(error);
  if (result !== undefined) {
    const text = stringifyResult(result);
    if (text !== undefined) out.result = truncateResultString(text);
  }
  let meta = call.responseMeta;
  if (meta === undefined && call.structuredResult !== undefined) {
    meta = call.structuredResult;
  }
  if (meta !== undefined) {
    const serialized = serializeMeta(meta);
    if (serialized.ok) out.responseMeta = serialized.value;
    else call.metaTruncated = true;
  }
  if (call.images.length > 0) out.images = call.images;
  out.logs = flushCallLogs(call);
  out.logsTruncated = Boolean(call.logsTruncated);
  out.imagesTruncated = Boolean(call.imagesTruncated);
  out.responseMetaTruncated = Boolean(call.metaTruncated);
  return out;
}

// ---------------------------------------------------------------------------
// Tracked timers (cleared on kernel reset / dispose)
// ---------------------------------------------------------------------------

const trackedTimers = new Set();

function clearTrackedTimers() {
  for (const handle of trackedTimers) {
    try {
      clearTimeout(handle);
    } catch {
      // ignore
    }
    try {
      clearInterval(handle);
    } catch {
      // ignore
    }
    try {
      clearImmediate(handle);
    } catch {
      // ignore
    }
  }
  trackedTimers.clear();
}

function reportTimerError(error) {
  reportAsyncDiagnostic('Uncaught ', error);
}

function trackedSetTimeout(callback, delay, ...args) {
  if (typeof callback !== 'function') {
    throw new TypeError(
      `The "callback" argument must be of type function. Received ${typeof callback}`,
    );
  }
  const handle = setTimeout(
    () => {
      trackedTimers.delete(handle);
      try {
        callback.apply(handle, args);
      } catch (error) {
        reportTimerError(error);
      }
    },
    delay,
  );
  trackedTimers.add(handle);
  return handle;
}

function trackedClearTimeout(handle) {
  if (handle === undefined || handle === null) return;
  trackedTimers.delete(handle);
  clearTimeout(handle);
}

function trackedSetInterval(callback, delay, ...args) {
  if (typeof callback !== 'function') {
    throw new TypeError(
      `The "callback" argument must be of type function. Received ${typeof callback}`,
    );
  }
  const handle = setInterval(() => {
    try {
      callback.apply(handle, args);
    } catch (error) {
      reportTimerError(error);
    }
  }, delay);
  trackedTimers.add(handle);
  return handle;
}

function trackedClearInterval(handle) {
  if (handle === undefined || handle === null) return;
  trackedTimers.delete(handle);
  clearInterval(handle);
}

function trackedSetImmediate(callback, ...args) {
  if (typeof callback !== 'function') {
    throw new TypeError(
      `The "callback" argument must be of type function. Received ${typeof callback}`,
    );
  }
  const handle = setImmediate(() => {
    trackedTimers.delete(handle);
    try {
      callback.apply(handle, args);
    } catch (error) {
      reportTimerError(error);
    }
  });
  trackedTimers.add(handle);
  return handle;
}

function trackedClearImmediate(handle) {
  if (handle === undefined || handle === null) return;
  trackedTimers.delete(handle);
  clearImmediate(handle);
}

function trackedQueueMicrotask(callback) {
  if (typeof callback !== 'function') {
    throw new TypeError(
      `The "callback" argument must be of type function. Received ${typeof callback}`,
    );
  }
  queueMicrotask(() => {
    try {
      callback();
    } catch (error) {
      reportTimerError(error);
    }
  });
}

// ---------------------------------------------------------------------------
// Process facade: real process semantics, but stdout/stdin stay protocol-safe
// ---------------------------------------------------------------------------

// The facade is a read-only Proxy over the real process: event-emitter methods
// that normally return `process` are wrapped so they return the facade instead
// of the raw object, and stdout/stderr/stdin resolve to frozen stub objects so
// internal stream fields (e.g. `_write`) cannot be reached or monkey-patched.
// Setting/deleting facade properties is rejected. D12 semantics are preserved:
// `exit`/`kill` still affect the worker process and are handled by process
// isolation + transparent rebuild. This is a best-effort protocol guard; it is
// not a sandbox (see the module header).
function createProcessFacade() {
  const safeOutputStream = Object.freeze({
    write(chunk, encoding, callback) {
      let cb = callback;
      if (typeof encoding === 'function') cb = encoding;
      const text =
        typeof chunk === 'string'
          ? chunk
          : Buffer.isBuffer(chunk)
            ? chunk.toString('utf8')
            : safeString(chunk);
      appendLog(text);
      if (typeof cb === 'function') {
        try {
          process.nextTick(cb);
        } catch {
          cb();
        }
      }
      return true;
    },
    end(chunk, encoding, callback) {
      if (chunk !== undefined && chunk !== null) {
        this.write(chunk, encoding);
      }
      const cb = typeof encoding === 'function' ? encoding : callback;
      if (typeof cb === 'function') cb();
      return this;
    },
    on() {
      return this;
    },
    once() {
      return this;
    },
    off() {
      return this;
    },
    removeListener() {
      return this;
    },
    emit() {
      return false;
    },
    pause() {
      return this;
    },
    resume() {
      return this;
    },
    isTTY: false,
    writable: true,
    readable: false,
    destroyed: false,
  });
  const stdinStub = Object.freeze({
    on() {
      return this;
    },
    once() {
      return this;
    },
    off() {
      return this;
    },
    removeListener() {
      return this;
    },
    pause() {
      return this;
    },
    resume() {
      return this;
    },
    setEncoding() {
      return this;
    },
    isTTY: false,
    readable: false,
    writable: false,
    destroyed: false,
  });
  let facade;
  facade = new Proxy(process, {
    get(target, prop) {
      if (prop === 'stdout' || prop === 'stderr') return safeOutputStream;
      if (prop === 'stdin') return stdinStub;
      if (prop === 'then') return undefined;
      const value = Reflect.get(target, prop, target);
      if (typeof value === 'function') {
        return function (...args) {
          const result = Reflect.apply(value, target, args);
          return result === target ? facade : result;
        };
      }
      return value;
    },
    set() {
      return false;
    },
    defineProperty() {
      return false;
    },
    deleteProperty() {
      return false;
    },
    setPrototypeOf() {
      return false;
    },
  });
  return facade;
}

// Route any main-realm stdout writes (e.g. console.log inside required/imported
// modules) into the current call logs instead of corrupting the protocol.
process.stdout.write = function routedStdoutWrite(chunk, encoding, callback) {
  let cb = callback;
  if (typeof encoding === 'function') cb = encoding;
  const text =
    typeof chunk === 'string'
      ? chunk
      : Buffer.isBuffer(chunk)
        ? chunk.toString('utf8')
        : safeString(chunk);
  appendLog(text);
  if (typeof cb === 'function') {
    try {
      process.nextTick(cb);
    } catch {
      cb();
    }
  }
  return true;
};

// ---------------------------------------------------------------------------
// require / importModule / nodeRepl / console
// ---------------------------------------------------------------------------

// ESM view of the protected process facade for `importModule("node:process")`:
// `.default` and named properties delegate to the same guarded Proxy used by
// the vm context, so required/imported code cannot reach the raw process
// object or its stdout/stderr streams through this module.
function createProcessModuleFacade(facade) {
  const target = Object.create(null);
  Object.defineProperty(target, 'default', {
    value: facade,
    enumerable: true,
    writable: false,
    configurable: false,
  });
  Object.defineProperty(target, Symbol.toStringTag, {
    value: 'Module',
    enumerable: false,
    configurable: false,
  });
  return new Proxy(target, {
    get(t, prop) {
      if (prop === 'default') return facade;
      if (prop === 'then') return undefined;
      if (prop === Symbol.toStringTag) return 'Module';
      return Reflect.get(facade, prop);
    },
    has(t, prop) {
      if (prop === 'default') return true;
      if (prop === 'then') return false;
      return prop in facade;
    },
    set() {
      return false;
    },
    defineProperty() {
      return false;
    },
    deleteProperty() {
      return false;
    },
    setPrototypeOf() {
      return false;
    },
  });
}

let sharedProcessModuleFacade = null;

function getProcessModuleFacade() {
  if (sharedProcessModuleFacade === null) {
    sharedProcessModuleFacade = createProcessModuleFacade(sharedProcess);
  }
  return sharedProcessModuleFacade;
}

function currentRequire() {
  return createRequire(path.join(process.cwd(), '__witcode_repl__.js'));
}

function createReplRequire() {
  function replRequire(specifier) {
    if (specifier === 'process' || specifier === 'node:process') {
      return sharedProcess;
    }
    return currentRequire()(specifier);
  }
  replRequire.resolve = function resolve(specifier, options) {
    if (options === undefined) return currentRequire().resolve(specifier);
    return currentRequire().resolve(specifier, options);
  };
  Object.defineProperty(replRequire, 'cache', {
    enumerable: true,
    get() {
      return currentRequire().cache;
    },
  });
  Object.defineProperty(replRequire, 'extensions', {
    enumerable: false,
    get() {
      return currentRequire().extensions;
    },
  });
  Object.defineProperty(replRequire, 'main', {
    enumerable: false,
    get() {
      return undefined;
    },
  });
  return replRequire;
}

async function importModule(specifier) {
  if (typeof specifier !== 'string' || specifier.length === 0) {
    throw new TypeError('importModule(specifier) requires a non-empty string');
  }
  if (specifier === 'node:process' || specifier === 'process') {
    return getProcessModuleFacade();
  }
  if (specifier.startsWith('node:') || specifier.startsWith('file://')) {
    return await import(specifier);
  }
  if (
    path.isAbsolute(specifier) ||
    specifier.startsWith('./') ||
    specifier.startsWith('../') ||
    specifier.startsWith('.\\') ||
    specifier.startsWith('..\\') ||
    specifier === '.' ||
    specifier === '..'
  ) {
    const resolvedPath = path.resolve(process.cwd(), specifier);
    return await import(pathToFileURL(resolvedPath).href);
  }
  try {
    const resolved = currentRequire().resolve(specifier);
    if (path.isAbsolute(resolved)) {
      return await import(pathToFileURL(resolved).href);
    }
    return await import(resolved);
  } catch (resolveError) {
    try {
      return await import(specifier);
    } catch {
      throw resolveError;
    }
  }
}

const homeDir =
  process.env.HOME ||
  process.env.USERPROFILE ||
  (() => {
    try {
      return os.homedir();
    } catch {
      return '';
    }
  })();
const tmpDir = (() => {
  try {
    return os.tmpdir();
  } catch {
    return process.env.TMPDIR || process.env.TEMP || process.env.TMP || '';
  }
})();

function normalizeImageMimeType(raw) {
  if (raw === undefined || raw === null) return 'image/png';
  if (typeof raw !== 'string') return null;
  const normalized = raw.trim().toLowerCase();
  if (normalized.length === 0) return 'image/png';
  if (normalized.length > MAX_MIME_TYPE_BYTES) return null;
  if (!/^[a-z0-9][a-z0-9.+-]*\/[a-z0-9][a-z0-9.+-]*$/.test(normalized)) return null;
  if (!ALLOWED_IMAGE_MIME_TYPES.has(normalized)) return null;
  return normalized;
}

function isValidBase64Shape(value) {
  if (typeof value !== 'string' || value.length === 0) return false;
  if (value.length % 4 === 1) return false;
  if (!/^[A-Za-z0-9+/]+={0,2}$/.test(value)) return false;
  if (value.includes('=') && value.length % 4 !== 0) return false;
  return true;
}

function getBytesLength(value) {
  if (ArrayBuffer.isView(value)) return value.byteLength;
  if (value instanceof ArrayBuffer) return value.byteLength;
  if (typeof value === 'string') return Buffer.byteLength(value, 'utf8');
  if (Array.isArray(value)) return value.length;
  return null;
}

const nodeRepl = {
  get cwd() {
    return process.cwd();
  },
  homeDir,
  tmpDir,
  write(text) {
    appendLog(typeof text === 'string' ? text : safeString(text));
  },
  emitImage(base64, mimeType) {
    let data = base64;
    let mime = mimeType;
    let rawBytes;
    let hasBytes = false;
    if (data && typeof data === 'object') {
      mime = data.mimeType || mime;
      if (typeof data.base64 === 'string') {
        data = data.base64;
      } else if (data.bytes !== undefined) {
        rawBytes = data.bytes;
        hasBytes = true;
        data = undefined;
      } else {
        data = undefined;
      }
    }
    if (!hasBytes && (typeof data !== 'string' || data.length === 0)) {
      throw new TypeError('nodeRepl.emitImage requires base64 image data');
    }
    if (!currentCall) return;
    const maxImages = Math.max(0, Math.floor(limits.maxImages));
    const maxBytes = Math.max(0, Math.floor(limits.imagesMaxBytes));
    if (currentCall.images.length >= maxImages) {
      currentCall.imagesTruncated = true;
      return;
    }
    const resolvedMime = normalizeImageMimeType(mime);
    if (resolvedMime === null) {
      currentCall.imagesTruncated = true;
      return;
    }
    const remaining = Math.max(0, maxBytes - currentCall.imageBytes);
    const mimeBytes = Buffer.byteLength(resolvedMime, 'utf8');
    let base64Data;
    if (hasBytes) {
      let byteLength = getBytesLength(rawBytes);
      let buffer;
      if (byteLength === null) {
        try {
          buffer = Buffer.from(rawBytes);
        } catch {
          throw new TypeError('nodeRepl.emitImage requires base64 image data');
        }
        byteLength = buffer.byteLength;
      }
      const estimatedLength = Math.ceil(byteLength / 3) * 4;
      if (
        mimeBytes > remaining ||
        estimatedLength > remaining - mimeBytes
      ) {
        currentCall.imagesTruncated = true;
        return;
      }
      try {
        if (buffer !== undefined) {
          base64Data = buffer.toString('base64');
        } else if (Buffer.isBuffer(rawBytes)) {
          base64Data = rawBytes.toString('base64');
        } else {
          base64Data = Buffer.from(rawBytes).toString('base64');
        }
      } catch {
        throw new TypeError('nodeRepl.emitImage requires base64 image data');
      }
    } else {
      if (mimeBytes > remaining || data.length > remaining - mimeBytes) {
        currentCall.imagesTruncated = true;
        return;
      }
      base64Data = data;
    }
    if (
      !isValidBase64Shape(base64Data) ||
      base64Data.length + mimeBytes > remaining
    ) {
      currentCall.imagesTruncated = true;
      return;
    }
    currentCall.imageBytes += base64Data.length + mimeBytes;
    currentCall.images.push({ base64: base64Data, mimeType: resolvedMime });
  },
  emitStructuredResult(value) {
    if (!currentCall) return;
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
      throw new TypeError('nodeRepl.emitStructuredResult requires an object');
    }
    currentCall.structuredResult = value;
  },
  setResponseMeta(meta) {
    if (!currentCall) return;
    if (!meta || typeof meta !== 'object' || Array.isArray(meta)) {
      throw new TypeError('nodeRepl.setResponseMeta requires a plain object');
    }
    if (
      !currentCall.responseMeta ||
      typeof currentCall.responseMeta !== 'object' ||
      Array.isArray(currentCall.responseMeta)
    ) {
      currentCall.responseMeta = {};
    }
    Object.assign(currentCall.responseMeta, meta);
  },
};

function logArgByteBudget() {
  return Math.max(1024, Math.floor(limits.logsMaxBytes));
}

function formatConsoleArgs(args) {
  const maxArgBytes = logArgByteBudget();
  let truncated = false;
  const boundedArgs = args.map((arg) => {
    if (typeof arg === 'string' && arg.length > maxArgBytes) {
      truncated = true;
      return truncateUtf8(arg, maxArgBytes);
    }
    return arg;
  });
  let text;
  try {
    text = formatWithOptions(
      {
        depth: 4,
        breakLength: 120,
        maxArrayLength: 200,
        maxStringLength: maxArgBytes,
      },
      ...boundedArgs,
    );
  } catch {
    text = boundedArgs.map((arg) => safeString(arg)).join(' ');
  }
  return { text, truncated };
}

function appendConsoleLine(text, truncated = false) {
  if (currentCall) {
    appendLogToCall(currentCall, `${text}\n`);
    if (truncated) currentCall.logsTruncated = true;
    return;
  }
  appendLog(`${text}\n`);
}

function consoleLabel(label) {
  return truncateUtf8(safeString(label), 256);
}

const consoleTimes = new Map();
const consoleCounts = new Map();
const replConsole = {
  log: (...args) => {
    const formatted = formatConsoleArgs(args);
    appendConsoleLine(formatted.text, formatted.truncated);
  },
  info: (...args) => {
    const formatted = formatConsoleArgs(args);
    appendConsoleLine(formatted.text, formatted.truncated);
  },
  warn: (...args) => {
    const formatted = formatConsoleArgs(args);
    appendConsoleLine(formatted.text, formatted.truncated);
  },
  error: (...args) => {
    const formatted = formatConsoleArgs(args);
    appendConsoleLine(formatted.text, formatted.truncated);
  },
  debug: (...args) => {
    const formatted = formatConsoleArgs(args);
    appendConsoleLine(formatted.text, formatted.truncated);
  },
  trace: (...args) => {
    const formatted = formatConsoleArgs(args);
    appendConsoleLine(formatted.text, formatted.truncated);
  },
  dir: (value) => {
    try {
      appendConsoleLine(
        inspect(value, {
          depth: 4,
          breakLength: 120,
          maxArrayLength: 200,
          maxStringLength: logArgByteBudget(),
        }),
      );
    } catch {
      appendConsoleLine(safeString(value));
    }
  },
  table: (value) => {
    try {
      appendConsoleLine(
        inspect(value, {
          depth: 4,
          breakLength: 120,
          maxArrayLength: 200,
          maxStringLength: logArgByteBudget(),
        }),
      );
    } catch {
      appendConsoleLine(safeString(value));
    }
  },
  assert: (condition, ...args) => {
    if (!condition) {
      if (args.length > 0) {
        const formatted = formatConsoleArgs(args);
        appendConsoleLine(`Assertion failed: ${formatted.text}`, formatted.truncated);
      } else {
        appendConsoleLine('Assertion failed');
      }
    }
  },
  time: (label = 'default') => {
    consoleTimes.set(consoleLabel(label), Date.now());
  },
  timeEnd: (label = 'default') => {
    const key = consoleLabel(label);
    const start = consoleTimes.get(key);
    if (start !== undefined) {
      consoleTimes.delete(key);
      appendConsoleLine(`${key}: ${Date.now() - start}ms`);
    }
  },
  count: (label = 'default') => {
    const key = consoleLabel(label);
    const count = (consoleCounts.get(key) || 0) + 1;
    consoleCounts.set(key, count);
    appendConsoleLine(`${key}: ${count}`);
  },
  group: (...args) => {
    if (args.length > 0) {
      const formatted = formatConsoleArgs(args);
      appendConsoleLine(formatted.text, formatted.truncated);
    }
  },
  groupEnd: () => {},
};

const sharedProcess = createProcessFacade();
const sharedRequire = createReplRequire();

// ---------------------------------------------------------------------------
// VM kernel
// ---------------------------------------------------------------------------

function buildSandbox() {
  const sandbox = {
    console: replConsole,
    process: sharedProcess,
    Buffer,
    URL,
    URLSearchParams,
    TextEncoder,
    TextDecoder,
    setTimeout: trackedSetTimeout,
    clearTimeout: trackedClearTimeout,
    setInterval: trackedSetInterval,
    clearInterval: trackedClearInterval,
    setImmediate: trackedSetImmediate,
    clearImmediate: trackedClearImmediate,
    queueMicrotask: trackedQueueMicrotask,
    structuredClone: globalThis.structuredClone,
    require: sharedRequire,
    importModule,
    nodeRepl,
  };
  if (typeof globalThis.performance !== 'undefined') {
    sandbox.performance = globalThis.performance;
  }
  const context = vm.createContext(sandbox, { name: 'witcode-node-repl' });
  try {
    new vm.Script('globalThis.global = globalThis;').runInContext(context);
  } catch {
    // ignore alias failure
  }
  return context;
}

let kernel = buildSandbox();

// Rebuilds the vm context and clears tracked timers and console statistics.
// This is a binding reset, not a process restart: Node's module cache
// (`require.cache`), main-realm prototypes, process.cwd()/env mutations, and
// untracked timers/callbacks created through `require("node:timers")` or
// `require("node:fs")` persist across a kernel reset.
function resetKernel() {
  clearTrackedTimers();
  consoleTimes.clear();
  consoleCounts.clear();
  kernel = buildSandbox();
}

// Best-effort top-level declaration collector for the async-IIFE fallback:
// declarations inside the IIFE are copied to globalThis so later cells can
// resolve them as bare identifiers.
function maskStringsAndComments(code) {
  let out = '';
  let i = 0;
  const n = code.length;
  while (i < n) {
    const ch = code[i];
    const next = code[i + 1];
    if (ch === '/' && next === '/') {
      while (i < n && code[i] !== '\n') {
        out += ' ';
        i += 1;
      }
      continue;
    }
    if (ch === '/' && next === '*') {
      out += '  ';
      i += 2;
      while (i < n && !(code[i] === '*' && code[i + 1] === '/')) {
        out += code[i] === '\n' ? '\n' : ' ';
        i += 1;
      }
      if (i < n) {
        out += '  ';
        i += 2;
      }
      continue;
    }
    if (ch === '"' || ch === "'" || ch === '`') {
      const quote = ch;
      out += ' ';
      i += 1;
      while (i < n) {
        const c = code[i];
        if (c === '\\') {
          out += '  ';
          i += 2;
          continue;
        }
        if (c === quote) {
          out += ' ';
          i += 1;
          break;
        }
        out += c === '\n' ? '\n' : ' ';
        i += 1;
      }
      continue;
    }
    out += ch;
    i += 1;
  }
  return out;
}

function collectDeclaredNames(code) {
  const masked = maskStringsAndComments(code);
  const names = new Set();
  const patterns = [
    /(?:^|[;\n{}])\s*(?:const|let|var)\s+([A-Za-z_$][\w$]*)/g,
    /(?:^|[;\n{}])\s*(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)/g,
    /(?:^|[;\n{}])\s*class\s+([A-Za-z_$][\w$]*)/g,
  ];
  for (const pattern of patterns) {
    let match;
    while ((match = pattern.exec(masked)) !== null) {
      const name = match[1];
      if (name && name !== 'let' && name !== 'const' && name !== 'var') {
        names.add(name);
      }
    }
  }
  return [...names];
}

function buildWrappedAsync(code) {
  const names = collectDeclaredNames(code);
  const persist = names
    .map(
      (name) =>
        `try { globalThis[${JSON.stringify(name)}] = ${name}; } catch (_witcodePersistError) {}`,
    )
    .join(' ');
  return `(async () => {\n${code}\n;${persist}\n})()`;
}

function awaitWithTimeout(promise, ms) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      const error = new Error(`Execution timed out after ${ms}ms`);
      error.name = 'TimeoutError';
      // Private module-scoped symbol: user code cannot forge this marker, so
      // timeout classification never relies on user-controlled name/message.
      Object.defineProperty(error, ASYNC_TIMEOUT_MARKER, { value: true });
      reject(error);
    }, Math.max(1, Math.trunc(ms)));
    Promise.resolve(promise).then(
      (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

async function runUserCode(code, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  let script;
  try {
    script = new vm.Script(code, { filename: 'node-repl' });
  } catch (directError) {
    let single;
    try {
      single = new vm.Script(
        `(async () => {\nreturn (\n${code}\n);\n})()`,
        { filename: 'node-repl' },
      );
    } catch {
      single = null;
    }
    if (single) {
      script = single;
    } else {
      let wrapped;
      try {
        wrapped = new vm.Script(buildWrappedAsync(code), {
          filename: 'node-repl',
        });
      } catch {
        throw directError;
      }
      script = wrapped;
    }
  }
  const syncTimeout = Math.max(1, Math.trunc(timeoutMs));
  const raw = script.runInContext(kernel, {
    timeout: syncTimeout,
    breakOnSigint: false,
    displayErrors: true,
  });
  if (
    raw !== null &&
    (typeof raw === 'object' || typeof raw === 'function') &&
    typeof raw.then === 'function'
  ) {
    const remaining = Math.max(1, deadline - Date.now());
    return await awaitWithTimeout(Promise.resolve(raw), remaining);
  }
  return raw;
}

// ---------------------------------------------------------------------------
// Protocol / request handling
// ---------------------------------------------------------------------------

function updateLimits(params) {
  const pick = (value, fallback) =>
    typeof value === 'number' && Number.isFinite(value) && value >= 0
      ? Math.floor(value)
      : fallback;
  limits = {
    logsMaxBytes: pick(params.logsMaxBytes, limits.logsMaxBytes),
    resultMaxBytes: pick(params.resultMaxBytes, limits.resultMaxBytes),
    imagesMaxBytes: pick(params.imagesMaxBytes, limits.imagesMaxBytes),
    maxImages: pick(params.maxImages, limits.maxImages),
    responseMetaMaxBytes: pick(
      params.responseMetaMaxBytes,
      limits.responseMetaMaxBytes,
    ),
  };
}

function sendResult(id, result) {
  const line = `${JSON.stringify({ jsonrpc: '2.0', id, result })}\n`;
  rawStdoutWrite(line);
}

function sendError(id, code, message) {
  const line = `${JSON.stringify({
    jsonrpc: '2.0',
    id,
    error: { code, message },
  })}\n`;
  rawStdoutWrite(line);
}

function updateWorkingDirectory(workingDirectory) {
  if (typeof workingDirectory !== 'string' || workingDirectory.length === 0) {
    return true;
  }
  try {
    const stat = fs.statSync(workingDirectory);
    if (!stat.isDirectory()) return false;
    process.chdir(workingDirectory);
    return true;
  } catch {
    return false;
  }
}

let disposed = false;

async function handleEval(id, params) {
  if (typeof params.code !== 'string') {
    sendResult(id, {
      logs: '',
      error: { name: 'TypeError', message: 'code must be a string' },
      kernelReset: false,
    });
    return;
  }
  const timeoutMs =
    typeof params.timeoutMs === 'number' &&
    Number.isFinite(params.timeoutMs) &&
    params.timeoutMs > 0
      ? Math.floor(params.timeoutMs)
      : DEFAULT_TIMEOUT_MS;
  updateLimits(params);
  const workingDirectory =
    typeof params.workingDirectory === 'string' ? params.workingDirectory : '';
  if (!updateWorkingDirectory(workingDirectory)) {
    sendResult(id, {
      logs: '',
      error: {
        name: 'Error',
        message: `working directory does not exist: ${workingDirectory}`,
      },
      kernelReset: false,
    });
    return;
  }
  const call = createCallState();
  currentCall = call;
  flushPendingDiagnostics(call);
  let resultValue;
  let errorValue;
  let kernelReset = false;
  try {
    resultValue = await runUserCode(params.code, timeoutMs);
  } catch (error) {
    const timeout = isTimeoutFailure(error);
    const info = normalizeError(error);
    if (timeout) {
      info.name = 'TimeoutError';
      if (typeof info.message !== 'string' || info.message.length === 0) {
        info.message = `Execution timed out after ${timeoutMs}ms`;
      }
      if (!info.message.includes('kernel reset')) {
        info.message = `${info.message}; ${KERNEL_RESET_NOTE}`;
      }
      resetKernel();
      kernelReset = true;
    }
    errorValue = info;
  }
  let output;
  try {
    output = finalizeCall(call, {
      result: resultValue,
      error: errorValue,
      kernelReset,
    });
  } finally {
    if (currentCall === call) currentCall = null;
  }
  sendResult(id, output);
}

async function handleLine(line) {
  const trimmed = line.trim();
  if (!trimmed) return;
  let message;
  try {
    message = JSON.parse(trimmed);
  } catch {
    try {
      rawStderrWrite('node-repl worker: ignored invalid JSON line\n');
    } catch {
      // ignore
    }
    return;
  }
  if (!message || typeof message !== 'object' || Array.isArray(message)) return;
  const id = message.id;
  const method = message.method;
  const params =
    message.params && typeof message.params === 'object' ? message.params : {};
  if (message.jsonrpc !== '2.0' || typeof method !== 'string') {
    if (id !== undefined) sendError(id, 'invalid-input', 'invalid JSON-RPC request');
    return;
  }
  if (method === 'repl/eval') {
    if (disposed) {
      sendError(id, 'disposed', 'node REPL worker is disposed');
      return;
    }
    try {
      await handleEval(id, params);
    } catch (error) {
      // Unexpected worker-side bug: reset the kernel and report a tool error.
      try {
        resetKernel();
      } catch {
        // ignore
      }
      const info = normalizeError(error);
      sendResult(id, {
        logs: '',
        error: { name: info.name, message: info.message },
        kernelReset: true,
      });
    }
    return;
  }
  if (method === 'repl/dispose') {
    disposed = true;
    clearTrackedTimers();
    currentCall = null;
    const response = `${JSON.stringify({
      jsonrpc: '2.0',
      id,
      result: { ok: true },
    })}\n`;
    rawStdoutWrite(response, () => {
      process.exit(0);
    });
    setTimeout(() => process.exit(0), 50).unref();
    return;
  }
  if (id !== undefined) {
    sendError(id, 'invalid-input', `unknown method: ${method}`);
  }
}

// ---------------------------------------------------------------------------
// Entrypoint
// ---------------------------------------------------------------------------

const rl = createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
  terminal: false,
});

let queue = Promise.resolve();
rl.on('line', (line) => {
  queue = queue
    .then(() => handleLine(line))
    .catch((error) => {
      try {
        const info = normalizeError(error);
        rawStderrWrite(`node-repl worker queue error: ${info.name}: ${info.message}\n`);
      } catch {
        // ignore
      }
    });
});

rl.on('close', () => {
  clearTrackedTimers();
  process.exit(0);
});

process.stdin.on('error', () => {
  clearTrackedTimers();
  process.exit(0);
});

// Keep the worker alive when user code creates fire-and-forget rejected
// promises or throwing timer callbacks; surface them in the active/next call's
// logs instead of silently dropping them. Awaited rejections are still
// reported as normal evaluation errors.
process.on('unhandledRejection', (reason) => {
  reportAsyncDiagnostic('[unhandled rejection] ', reason);
});
process.on('uncaughtException', (error) => {
  reportTimerError(error);
});

