#!/usr/bin/env node
// P17 executable-plugin fixture (decision 0019 §1-§3, §8-D).
//
// JSON-RPC 2.0, one JSON object per line, over stdin/stdout. stdout is
// protocol-only; every diagnostic goes to stderr. The fixture is deliberately
// dependency-free so it can be spawned by hosts, acceptance scripts and manual
// `just dev` sessions without a network install.
//
// Methods (host -> plugin):
//   initialize            {hostVersion, pluginId, grants}
//                         -> {protocolVersion, capabilities}
//   capability/call       {requestId, capability, payload}
//                         -> {requestId, ok, payload|error}
//   capability/subscribe  {requestId, capability, filter}
//                         -> {requestId, subscriptionId}
//   shutdown              {}
//                         -> {}
//
// Notifications (plugin -> host):
//   ready  {protocolVersion}
//   event  {subscriptionId, payload}
//   log    {level, message}   (mirrored to stderr; never written to stdout)
//
// `--crash` exits with a non-zero status before reading any request so hosts
// can exercise crash isolation. `--fixture` is the value declared in
// plugin.json `extension.host.args`; it only changes a stderr log line.

import readline from "node:readline";

const PROTOCOL_VERSION = "1";
const CAPABILITIES = ["echo", "echo.events"];
const KNOWN_GRANTS = [
  "sessions.read",
  "sessions.write",
  "sessions.fullAccess",
  "notifications",
  "ui_slots",
  "mcp",
];
const KNOWN_GRANT_OBJECT_KEYS = [
  "sessionsRead",
  "sessionsWrite",
  "sessionsFullAccess",
  "notifications",
  "uiSlots",
  "mcp",
];

const args = process.argv.slice(2);
if (args.includes("--crash")) {
  process.stderr.write("[echo-host] crash requested by --crash; exiting before initialization\n");
  process.exit(1);
}

let initialized = false;
let shuttingDown = false;
let nextSubscriptionId = 1;
const subscriptions = new Map();

function log(level, message) {
  process.stderr.write(`[echo-host] ${level} ${message}\n`);
  // `log` notifications are audit-only; the host decides what to keep.
  if (initialized && !shuttingDown) {
    notify("log", { level, message });
  }
}

function send(message) {
  process.stdout.write(`${JSON.stringify(message)}\n`);
}

function respond(id, result) {
  send({ jsonrpc: "2.0", id, result });
}

function respondError(id, code, message, data) {
  const error = { code, message };
  if (data !== undefined) {
    error.data = data;
  }
  send({ jsonrpc: "2.0", id, error });
}

function notify(method, params) {
  send({ jsonrpc: "2.0", method, params });
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function assertObject(value, label) {
  if (!isPlainObject(value)) {
    throw new ProtocolError(-32602, `${label} must be an object`);
  }
}

function assertKeys(value, allowed, label) {
  for (const key of Object.keys(value)) {
    if (!allowed.includes(key)) {
      throw new ProtocolError(-32602, `${label} has unknown field ${JSON.stringify(key)}`);
    }
  }
}

function assertString(value, label) {
  if (typeof value !== "string") {
    throw new ProtocolError(-32602, `${label} must be a string`);
  }
}

function assertRequestId(value) {
  if (typeof value !== "string" && !(typeof value === "number" && Number.isFinite(value))) {
    throw new ProtocolError(-32602, "requestId must be a string or a finite number");
  }
}

function validateGrants(grants) {
  if (Array.isArray(grants)) {
    for (const grant of grants) {
      if (typeof grant !== "string" || !KNOWN_GRANTS.includes(grant)) {
        throw new ProtocolError(-32602, `grants contains unknown grant ${JSON.stringify(grant)}`);
      }
    }
    return;
  }
  if (isPlainObject(grants)) {
    assertKeys(grants, KNOWN_GRANT_OBJECT_KEYS, "initialize.params.grants");
    for (const [key, value] of Object.entries(grants)) {
      if (typeof value !== "boolean") {
        throw new ProtocolError(-32602, `initialize.params.grants.${key} must be a boolean`);
      }
    }
    return;
  }
  throw new ProtocolError(-32602, "initialize.params.grants must be an array or an object");
}

class ProtocolError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

function handleInitialize(id, params) {
  assertObject(params, "initialize.params");
  assertKeys(params, ["hostVersion", "pluginId", "grants"], "initialize.params");
  assertString(params.hostVersion, "initialize.params.hostVersion");
  assertString(params.pluginId, "initialize.params.pluginId");
  if (params.pluginId !== "echo-host") {
    throw new ProtocolError(
      -32602,
      `initialize.params.pluginId must be "echo-host", got ${JSON.stringify(params.pluginId)}`,
    );
  }
  validateGrants(params.grants);
  if (initialized) {
    throw new ProtocolError(-32600, "initialize may only be called once");
  }
  initialized = true;
  respond(id, { protocolVersion: PROTOCOL_VERSION, capabilities: [...CAPABILITIES] });
  notify("ready", { protocolVersion: PROTOCOL_VERSION });
  log("info", `initialized for ${params.pluginId} on host ${params.hostVersion}`);
}

function handleCall(id, params) {
  assertObject(params, "capability/call.params");
  assertKeys(params, ["requestId", "capability", "payload"], "capability/call.params");
  assertRequestId(params.requestId);
  assertString(params.capability, "capability/call.params.capability");
  if (!Object.prototype.hasOwnProperty.call(params, "payload")) {
    throw new ProtocolError(-32602, "capability/call.params.payload is required");
  }
  if (!initialized) {
    throw new ProtocolError(-32600, "capability/call before initialize");
  }

  if (params.capability !== "echo") {
    respond(id, {
      requestId: params.requestId,
      ok: false,
      error: `echo-host does not provide capability ${JSON.stringify(params.capability)}`,
    });
    return;
  }

  respond(id, {
    requestId: params.requestId,
    ok: true,
    payload: {
      echo: params.payload,
      pluginId: "echo-host",
      receivedAt: new Date().toISOString(),
    },
  });
}

function handleSubscribe(id, params) {
  assertObject(params, "capability/subscribe.params");
  assertKeys(params, ["requestId", "capability", "filter"], "capability/subscribe.params");
  assertRequestId(params.requestId);
  assertString(params.capability, "capability/subscribe.params.capability");
  if (!initialized) {
    throw new ProtocolError(-32600, "capability/subscribe before initialize");
  }
  if (params.capability !== "echo.events") {
    respondError(
      id,
      -32601,
      `echo-host does not provide subscription ${JSON.stringify(params.capability)}`,
    );
    return;
  }

  const filter = params.filter ?? {};
  if (!isPlainObject(filter)) {
    throw new ProtocolError(-32602, "capability/subscribe.params.filter must be an object");
  }
  let intervalMs = 50;
  if (filter.intervalMs !== undefined) {
    if (typeof filter.intervalMs !== "number" || !Number.isFinite(filter.intervalMs)) {
      throw new ProtocolError(-32602, "filter.intervalMs must be a finite number");
    }
    intervalMs = Math.min(1000, Math.max(10, Math.floor(filter.intervalMs)));
  }

  const subscriptionId = nextSubscriptionId++;
  let seq = 0;
  const timer = setInterval(() => {
    if (shuttingDown) {
      return;
    }
    seq += 1;
    notify("event", {
      subscriptionId,
      payload: {
        seq,
        filter,
        pluginId: "echo-host",
        at: new Date().toISOString(),
      },
    });
  }, intervalMs);
  timer.unref();
  subscriptions.set(subscriptionId, timer);

  respond(id, { requestId: params.requestId, subscriptionId });
  log("info", `subscription ${subscriptionId} started for ${params.capability}`);
}

function handleShutdown(id, params) {
  if (params !== undefined) {
    assertObject(params, "shutdown.params");
    assertKeys(params, [], "shutdown.params");
  }
  shuttingDown = true;
  for (const timer of subscriptions.values()) {
    clearInterval(timer);
  }
  subscriptions.clear();
  respond(id, {});
  log("info", "shutdown requested; exiting");
  // Give stdout a tick to flush before the process leaves.
  setTimeout(() => process.exit(0), 10);
}

function handleRequest(message) {
  if (!isPlainObject(message)) {
    respondError(null, -32600, "request must be a JSON object");
    return;
  }
  if (message.jsonrpc !== "2.0") {
    respondError(message.id ?? null, -32600, 'jsonrpc must be "2.0"');
    return;
  }
  const id = message.id;
  if (id === undefined || id === null) {
    respondError(null, -32600, "request id is required");
    return;
  }
  assertRequestId(id);
  assertString(message.method, "method");
  const params = message.params ?? {};
  assertObject(params, "params");
  assertKeys(message, ["jsonrpc", "id", "method", "params"], "request");

  switch (message.method) {
    case "initialize":
      handleInitialize(id, params);
      break;
    case "capability/call":
      handleCall(id, params);
      break;
    case "capability/subscribe":
      handleSubscribe(id, params);
      break;
    case "shutdown":
      handleShutdown(id, params);
      break;
    default:
      respondError(id, -32601, `unknown method ${JSON.stringify(message.method)}`);
      break;
  }
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

rl.on("line", (line) => {
  if (shuttingDown) {
    return;
  }
  const trimmed = line.trim();
  if (trimmed.length === 0) {
    return;
  }
  let message;
  try {
    message = JSON.parse(trimmed);
  } catch (error) {
    respondError(null, -32700, `invalid JSON: ${error.message}`);
    return;
  }
  try {
    handleRequest(message);
  } catch (error) {
    if (error instanceof ProtocolError) {
      respondError(message && message.id !== undefined ? message.id : null, error.code, error.message);
    } else {
      respondError(
        message && message.id !== undefined ? message.id : null,
        -32603,
        `internal error: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
  }
});

rl.on("close", () => {
  shuttingDown = true;
  for (const timer of subscriptions.values()) {
    clearInterval(timer);
  }
  subscriptions.clear();
  process.exit(0);
});

process.on("uncaughtException", (error) => {
  process.stderr.write(
    `[echo-host] fatal ${error instanceof Error ? error.stack ?? error.message : String(error)}\n`,
  );
  process.exit(2);
});
