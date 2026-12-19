#!/usr/bin/env node
/**
 * WitCode P2 fixture self-test.
 *
 * Checks:
 *   - events-10k.jsonl: 10,000 lines, JSON envelope v1, UUID v7 ids, contiguous seq,
 *     registered session-domain kinds, payload shapes, call_id references, file size,
 *     scenario coverage, and deriveMessages determinism.
 *   - events-corrupt.jsonl: exactly 100 lines, only line 42 fails JSON parsing.
 *   - events-golden.jsonl: 31 lines, deriveMessages output equals golden-expected.json.
 *
 * Exits non-zero on any failure.
 */

import assert from 'node:assert';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const DIR = dirname(fileURLToPath(import.meta.url));
const MISSING_BODY = 'tool result missing (interrupted)';

const SESSION_KINDS = new Set([
  'session/created',
  'session/resumed',
  'session/closed',
  'turn/started',
  'turn/completed',
  'turn/aborted',
  'step/started',
  'step/completed',
  'step/interrupted',
  'message/user',
  'message/assistant',
  'message/tool',
  'tool/intent',
  'tool/call',
  'tool/result',
  'approval/asked',
  'approval/decided',
  'approval/policy',
  'profile/switching',
  'profile/switched',
  'profile/switch_failed',
]);

const AGENT_KINDS = new Set([
  'agent/text_delta',
  'agent/tool_args_delta',
  'agent/state_changed',
  'agent/heartbeat',
  'store/corrupted',
]);

const CAPABILITY_KINDS = new Set(['capability/mounted', 'capability/unmounted']);

const ENVELOPE_KEYS = new Set([
  'version',
  'id',
  'session_id',
  'seq',
  'ts',
  'domain',
  'kind',
  'agent_id',
  'turn_id',
  'step_id',
  'payload',
]);

const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const UUID_V7_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const TS_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/;

const failures = [];
function fail(message) {
  failures.push(message);
}
function check(condition, message) {
  if (!condition) fail(message);
}
function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}
function domainForKind(kind) {
  if (SESSION_KINDS.has(kind)) return 'session';
  if (AGENT_KINDS.has(kind)) return 'agent';
  if (CAPABILITY_KINDS.has(kind)) return 'capability';
  return null;
}
function sha256(buffer) {
  return createHash('sha256').update(buffer).digest('hex');
}
function countLines(text) {
  return text.endsWith('\n')
    ? text.slice(0, -1).split('\n').length
    : text.split('\n').length;
}
function readTextFile(name) {
  const buffer = readFileSync(join(DIR, name));
  const text = buffer.toString('utf8');
  return { name, buffer, text };
}
function readJsonl(name) {
  const file = readTextFile(name);
  check(
    file.text.charCodeAt(0) !== 0xfeff,
    `${name}: unexpected UTF-8 BOM`,
  );
  check(!file.text.includes('\r'), `${name}: expected LF line endings only`);
  const lines = file.text.split('\n');
  if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop();
  return { ...file, lines };
}

/* ------------------------------------------------------------------ */
/* envelope and payload validation                                     */
/* ------------------------------------------------------------------ */

function requireString(object, key, where, optional = false) {
  if (!(key in object)) {
    if (!optional) fail(`${where}: payload.${key} is missing`);
    return;
  }
  if (typeof object[key] !== 'string') {
    fail(`${where}: payload.${key} must be a string`);
  }
}
function requireInteger(object, key, where, minimum = null, optional = false) {
  if (!(key in object)) {
    if (!optional) fail(`${where}: payload.${key} is missing`);
    return;
  }
  const value = object[key];
  if (!Number.isInteger(value)) {
    fail(`${where}: payload.${key} must be an integer`);
    return;
  }
  if (minimum !== null && value < minimum) {
    fail(`${where}: payload.${key} must be >= ${minimum}`);
  }
}
function requireBoolean(object, key, where, optional = false) {
  if (!(key in object)) {
    if (!optional) fail(`${where}: payload.${key} is missing`);
    return;
  }
  if (typeof object[key] !== 'boolean') {
    fail(`${where}: payload.${key} must be a boolean`);
  }
}
function requireObject(object, key, where) {
  if (!isPlainObject(object[key])) {
    fail(`${where}: payload.${key} must be a JSON object`);
  }
}
function requireStringArray(object, key, where) {
  if (!Array.isArray(object[key])) {
    fail(`${where}: payload.${key} must be an array`);
    return;
  }
  object[key].forEach((value, index) => {
    if (typeof value !== 'string') {
      fail(`${where}: payload.${key}[${index}] must be a string`);
    }
  });
}

function validateToolCalls(payload, where) {
  if (!Array.isArray(payload.tool_calls)) {
    fail(`${where}: payload.tool_calls must be an array`);
    return;
  }
  payload.tool_calls.forEach((call, index) => {
    const callWhere = `${where}.tool_calls[${index}]`;
    if (!isPlainObject(call)) {
      fail(`${callWhere}: must be a JSON object`);
      return;
    }
    if (typeof call.call_id !== 'string') {
      fail(`${callWhere}.call_id must be a string`);
    }
    if (typeof call.name !== 'string') {
      fail(`${callWhere}.name must be a string`);
    }
    if (!isPlainObject(call.args)) {
      fail(`${callWhere}.args must be a JSON object`);
    }
  });
}

function validatePayload(kind, payload, where) {
  switch (kind) {
    case 'session/created':
      requireString(payload, 'workspace_key', where);
      requireString(payload, 'workspace_path', where);
      requireString(payload, 'profile_id', where, true);
      break;
    case 'session/resumed':
      requireInteger(payload, 'from_seq', where, 0);
      break;
    case 'session/closed':
      requireString(payload, 'reason', where);
      break;
    case 'turn/started':
      requireInteger(payload, 'run_count', where, 1);
      break;
    case 'turn/completed':
      requireString(payload, 'status', where);
      requireString(payload, 'stop_reason', where, true);
      break;
    case 'turn/aborted':
      requireString(payload, 'reason', where);
      break;
    case 'step/started':
    case 'step/completed':
      requireInteger(payload, 'round', where, 1);
      break;
    case 'step/interrupted':
      requireString(payload, 'reason', where);
      break;
    case 'message/user':
      requireString(payload, 'text', where);
      if ('attachments' in payload) {
        check(
          Array.isArray(payload.attachments),
          `${where}: payload.attachments must be an array`,
        );
      }
      break;
    case 'message/assistant':
      requireString(payload, 'text', where, true);
      validateToolCalls(payload, where);
      break;
    case 'message/tool':
      requireString(payload, 'call_id', where);
      requireString(payload, 'status', where);
      requireString(payload, 'body', where, true);
      requireBoolean(payload, 'truncated', where, true);
      break;
    case 'tool/intent':
      requireString(payload, 'call_id', where);
      requireString(payload, 'name', where);
      requireObject(payload, 'args', where);
      requireStringArray(payload, 'target_paths', where);
      break;
    case 'tool/call':
      requireString(payload, 'call_id', where);
      requireString(payload, 'name', where);
      requireObject(payload, 'args', where);
      break;
    case 'tool/result':
      requireString(payload, 'call_id', where);
      requireString(payload, 'status', where);
      requireInteger(payload, 'code', where, null, true);
      requireString(payload, 'summary', where, true);
      requireString(payload, 'body', where, true);
      requireStringArray(payload, 'artifact_refs', where);
      break;
    case 'approval/asked':
      requireString(payload, 'correlation_id', where);
      requireString(payload, 'subject', where);
      requireString(payload, 'reason', where);
      break;
    case 'approval/decided':
      requireString(payload, 'correlation_id', where);
      requireString(payload, 'outcome', where);
      break;
    case 'approval/policy':
      check('policy' in payload, `${where}: payload.policy is missing`);
      break;
    case 'profile/switching':
    case 'profile/switched':
      requireString(payload, 'from', where);
      requireString(payload, 'to', where);
      break;
    case 'profile/switch_failed':
      requireString(payload, 'from', where);
      requireString(payload, 'to', where);
      requireString(payload, 'diagnostics', where, true);
      break;
    default:
      fail(`${where}: unvalidated kind ${kind}`);
  }
}

function validateEnvelope(event, where, expectedSeq) {
  if (!isPlainObject(event)) {
    fail(`${where}: line is not a JSON object`);
    return false;
  }
  for (const key of ENVELOPE_KEYS) {
    if (!(key in event)) fail(`${where}: envelope.${key} is missing`);
  }
  for (const key of Object.keys(event)) {
    if (!ENVELOPE_KEYS.has(key)) fail(`${where}: unknown envelope key ${key}`);
  }

  check(
    event.version === 1,
    `${where}: version must be 1, got ${JSON.stringify(event.version)}`,
  );
  check(
    typeof event.id === 'string' && UUID_V7_RE.test(event.id),
    `${where}: id is not a lowercase UUID v7: ${JSON.stringify(event.id)}`,
  );
  check(
    typeof event.session_id === 'string' && UUID_RE.test(event.session_id),
    `${where}: session_id is not a UUID: ${JSON.stringify(event.session_id)}`,
  );
  check(
    Number.isInteger(event.seq) && event.seq === expectedSeq,
    `${where}: seq must be ${expectedSeq}, got ${JSON.stringify(event.seq)}`,
  );
  check(
    typeof event.ts === 'string' &&
      TS_RE.test(event.ts) &&
      !Number.isNaN(Date.parse(event.ts)),
    `${where}: ts is not RFC3339 UTC with milliseconds: ${JSON.stringify(event.ts)}`,
  );

  // UUID v7 must carry the same 48-bit millisecond timestamp as ts.
  if (
    typeof event.id === 'string' &&
    UUID_V7_RE.test(event.id) &&
    typeof event.ts === 'string' &&
    TS_RE.test(event.ts)
  ) {
    const idTimestamp = parseInt(
      event.id.slice(0, 8) + event.id.slice(9, 13),
      16,
    );
    check(
      idTimestamp === Date.parse(event.ts),
      `${where}: UUID v7 timestamp does not match ts`,
    );
  }

  const expectedDomain = domainForKind(event.kind);
  check(expectedDomain !== null, `${where}: unregistered kind ${event.kind}`);
  if (expectedDomain !== null) {
    check(
      event.domain === expectedDomain,
      `${where}: domain ${event.domain} does not match kind ${event.kind}`,
    );
  }
  check(
    event.agent_id === null || typeof event.agent_id === 'string',
    `${where}: agent_id must be null or string`,
  );
  check(
    event.turn_id === null || typeof event.turn_id === 'string',
    `${where}: turn_id must be null or string`,
  );
  check(
    event.step_id === null || typeof event.step_id === 'string',
    `${where}: step_id must be null or string`,
  );
  if (!isPlainObject(event.payload)) {
    fail(`${where}: payload must be a JSON object`);
    return false;
  }
  if (expectedDomain === 'session') {
    validatePayload(event.kind, event.payload, where);
  }
  return true;
}

/* ------------------------------------------------------------------ */
/* deriveMessages v0 reference implementation                          */
/* ------------------------------------------------------------------ */

function deriveMessages(events) {
  const messages = [];
  const warnings = [];
  const unmatched_calls = [];
  const paired_calls = [];
  const discarded_duplicates = [];

  let open = null; // { callIds: string[], resolved: Set<string> }
  const knownCalls = new Map(); // call_id -> batch
  const seenResults = new Set();

  function flushOpen(reason) {
    if (!open) return;
    for (const callId of open.callIds) {
      if (open.resolved.has(callId)) continue;
      messages.push({
        role: 'tool',
        tool_call_id: callId,
        content: MISSING_BODY,
      });
      unmatched_calls.push(callId);
      warnings.push({ kind: reason, call_id: callId });
    }
    open = null;
  }

  for (const event of events) {
    if (event.kind === 'message/user') {
      flushOpen('batch_interrupted');
      messages.push({ role: 'user', content: event.payload.text });
      continue;
    }

    if (event.kind === 'message/assistant') {
      flushOpen('batch_interrupted');
      const toolCalls = Array.isArray(event.payload.tool_calls)
        ? event.payload.tool_calls
        : [];
      const message = { role: 'assistant', content: event.payload.text ?? null };
      if (toolCalls.length > 0) {
        message.tool_calls = toolCalls.map((call) => ({
          call_id: call.call_id,
          name: call.name,
          args: call.args,
        }));
      }
      messages.push(message);

      if (toolCalls.length > 0) {
        open = {
          callIds: toolCalls.map((call) => call.call_id),
          resolved: new Set(),
        };
        for (const callId of open.callIds) knownCalls.set(callId, open);
      } else {
        open = null;
      }
      continue;
    }

    if (event.kind === 'message/tool') {
      const callId = event.payload.call_id;
      if (seenResults.has(callId)) {
        warnings.push({ kind: 'duplicate_observation', call_id: callId });
        discarded_duplicates.push(callId);
        continue;
      }
      const batch = knownCalls.get(callId);
      if (!batch) {
        warnings.push({ kind: 'orphan_tool_result', call_id: callId });
        continue;
      }
      if (batch !== open) {
        // Result for a batch that has already been settled (e.g. late result
        // after a synthesized missing observation). Do not splice it in.
        warnings.push({ kind: 'late_tool_result', call_id: callId });
        continue;
      }
      seenResults.add(callId);
      batch.resolved.add(callId);
      paired_calls.push(callId);
      messages.push({
        role: 'tool',
        tool_call_id: callId,
        content: event.payload.body ?? '',
      });
      if (batch.resolved.size === batch.callIds.length) open = null;
    }
  }

  flushOpen('batch_unterminated');
  return {
    messages,
    paired_calls,
    unmatched_calls,
    discarded_duplicates,
    warnings,
  };
}

/* ------------------------------------------------------------------ */
/* 10k validation                                                      */
/* ------------------------------------------------------------------ */

function validate10k() {
  const file = readJsonl('events-10k.jsonl');
  check(
    file.lines.length === 10_000,
    `events-10k.jsonl: expected 10000 lines, got ${file.lines.length}`,
  );

  const events = [];
  const ids = new Set();
  const sessionIds = new Set();
  const kindCounts = Object.create(null);
  const knownCalls = new Set();
  const callToBatch = new Map();
  const batches = [];
  const seenResults = new Set();
  const duplicateObservations = [];
  let previousTimestamp = null;

  file.lines.forEach((line, index) => {
    const lineNumber = index + 1;
    const where = `events-10k.jsonl:${lineNumber}`;
    let event;
    try {
      event = JSON.parse(line);
    } catch (error) {
      fail(`${where}: invalid JSON: ${error.message}`);
      return;
    }
    if (!validateEnvelope(event, where, lineNumber)) return;
    events.push(event);

    if (ids.has(event.id)) fail(`${where}: duplicate id ${event.id}`);
    ids.add(event.id);
    sessionIds.add(event.session_id);
    kindCounts[event.kind] = (kindCounts[event.kind] ?? 0) + 1;

    const timestamp = Date.parse(event.ts);
    if (previousTimestamp !== null) {
      check(
        timestamp > previousTimestamp,
        `${where}: ts is not strictly increasing`,
      );
    }
    previousTimestamp = timestamp;

    if (event.kind === 'message/assistant') {
      const toolCalls = event.payload.tool_calls;
      if (toolCalls.length > 0) {
        const batch = {
          callIds: toolCalls.map((call) => call.call_id),
          results: new Set(),
        };
        batches.push(batch);
        for (const call of toolCalls) {
          if (knownCalls.has(call.call_id)) {
            fail(`${where}: duplicate tool call_id ${call.call_id}`);
          }
          knownCalls.add(call.call_id);
          callToBatch.set(call.call_id, batch);
        }
      }
    } else if (event.kind === 'message/tool') {
      const callId = event.payload.call_id;
      if (!knownCalls.has(callId)) {
        fail(
          `${where}: message/tool call_id ${callId} not found in an earlier assistant tool_calls`,
        );
      } else if (seenResults.has(callId)) {
        duplicateObservations.push(callId);
      } else {
        seenResults.add(callId);
        callToBatch.get(callId).results.add(callId);
      }
    } else if (
      event.kind === 'tool/intent' ||
      event.kind === 'tool/call' ||
      event.kind === 'tool/result'
    ) {
      const callId = event.payload.call_id;
      if (!knownCalls.has(callId)) {
        fail(
          `${where}: ${event.kind} call_id ${callId} not found in an earlier assistant tool_calls`,
        );
      }
    }
  });

  check(
    sessionIds.size === 1,
    `events-10k.jsonl: expected one fixed session_id, got ${sessionIds.size}`,
  );
  check(
    events.length === 10_000,
    `events-10k.jsonl: only ${events.length} events parsed successfully`,
  );

  let missingResults = 0;
  let completeBatches = 0;
  let incompleteBatches = 0;
  let realResults = 0;
  for (const batch of batches) {
    realResults += batch.results.size;
    if (batch.results.size === batch.callIds.length) {
      completeBatches += 1;
    } else {
      incompleteBatches += 1;
      missingResults += batch.callIds.length - batch.results.size;
    }
  }

  check(
    completeBatches >= 20,
    `events-10k.jsonl: expected >= 20 complete tool batches, got ${completeBatches}`,
  );
  check(
    incompleteBatches >= 1,
    'events-10k.jsonl: expected at least one batch with missing results',
  );
  check(
    missingResults >= 1,
    'events-10k.jsonl: expected at least one missing tool result',
  );
  check(
    duplicateObservations.length >= 1,
    'events-10k.jsonl: expected at least one duplicate observation',
  );

  const missingKinds = [...SESSION_KINDS].filter((kind) => !kindCounts[kind]);
  check(
    missingKinds.length === 0,
    `events-10k.jsonl: session kinds not covered: ${missingKinds.join(', ')}`,
  );

  const derived1 = deriveMessages(events);
  const derived2 = deriveMessages(JSON.parse(JSON.stringify(events)));
  const deterministic =
    JSON.stringify(derived1) === JSON.stringify(derived2);
  check(deterministic, 'events-10k.jsonl: deriveMessages is not deterministic');
  check(
    derived1.unmatched_calls.length === missingResults,
    `events-10k.jsonl: derive unmatched (${derived1.unmatched_calls.length}) != missing results (${missingResults})`,
  );
  check(
    derived1.paired_calls.length === realResults,
    `events-10k.jsonl: derive paired (${derived1.paired_calls.length}) != real results (${realResults})`,
  );
  check(
    derived1.discarded_duplicates.length === duplicateObservations.length,
    `events-10k.jsonl: derive duplicates (${derived1.discarded_duplicates.length}) != duplicate observations (${duplicateObservations.length})`,
  );
  check(
    derived1.warnings.length === missingResults + duplicateObservations.length,
    `events-10k.jsonl: derive warnings (${derived1.warnings.length}) != missing+duplicates (${missingResults + duplicateObservations.length})`,
  );
  check(
    derived1.messages.length ===
      (kindCounts['message/user'] ?? 0) +
        (kindCounts['message/assistant'] ?? 0) +
        realResults +
        missingResults,
    'events-10k.jsonl: derived message count does not match user+assistant+paired+synthesized results',
  );

  console.log('[ok] events-10k.jsonl');
  console.log(
    `     lines=${file.lines.length} bytes=${file.buffer.length} sha256=${sha256(file.buffer)}`,
  );
  const kindSummary = Object.keys(kindCounts)
    .sort()
    .map((kind) => `${kind}=${kindCounts[kind]}`)
    .join(' ');
  console.log(`     kinds: ${kindSummary}`);
  console.log(
    `     batches=${batches.length} complete=${completeBatches} incomplete=${incompleteBatches} missing_results=${missingResults} duplicate_observations=${duplicateObservations.length} approvals=${kindCounts['approval/asked'] ?? 0}`,
  );
  console.log(
    `     derive: messages=${derived1.messages.length} paired=${derived1.paired_calls.length} unmatched=${derived1.unmatched_calls.length} warnings=${derived1.warnings.length} deterministic=${deterministic}`,
  );
  console.log(
    `     derive_sha256=${sha256(Buffer.from(JSON.stringify(derived1), 'utf8'))}`,
  );

  return {
    lines: file.lines.length,
    bytes: file.buffer.length,
    batches: batches.length,
    completeBatches,
    incompleteBatches,
    missingResults,
    duplicateObservations: duplicateObservations.length,
    derived: derived1,
  };
}

/* ------------------------------------------------------------------ */
/* corrupt fixture validation                                          */
/* ------------------------------------------------------------------ */

function validateCorrupt() {
  const file = readJsonl('events-corrupt.jsonl');
  check(
    file.lines.length === 100,
    `events-corrupt.jsonl: expected 100 lines, got ${file.lines.length}`,
  );

  let parseFailures = 0;
  let failedLine = null;
  let validLines = 0;
  let previousTimestamp = null;

  file.lines.forEach((line, index) => {
    const lineNumber = index + 1;
    const where = `events-corrupt.jsonl:${lineNumber}`;
    let event;
    try {
      event = JSON.parse(line);
    } catch {
      parseFailures += 1;
      failedLine = lineNumber;
      return;
    }
    validLines += 1;
    if (!validateEnvelope(event, where, lineNumber)) return;
    const timestamp = Date.parse(event.ts);
    if (previousTimestamp !== null) {
      check(
        timestamp > previousTimestamp,
        `${where}: ts is not strictly increasing across valid lines`,
      );
    }
    previousTimestamp = timestamp;
  });

  check(
    parseFailures === 1,
    `events-corrupt.jsonl: expected exactly one parse failure, got ${parseFailures}`,
  );
  check(
    failedLine === 42,
    `events-corrupt.jsonl: expected line 42 to fail, got ${failedLine}`,
  );
  check(
    validLines === 99,
    `events-corrupt.jsonl: expected 99 valid lines, got ${validLines}`,
  );

  console.log(
    `[ok] events-corrupt.jsonl lines=${file.lines.length} bytes=${file.buffer.length} valid=${validLines} parse_failure_line=${failedLine} (expected) sha256=${sha256(file.buffer)}`,
  );
}

/* ------------------------------------------------------------------ */
/* golden fixture validation                                           */
/* ------------------------------------------------------------------ */

function validateGolden() {
  const file = readJsonl('events-golden.jsonl');
  check(
    file.lines.length === 31,
    `events-golden.jsonl: expected 31 lines, got ${file.lines.length}`,
  );

  const events = [];
  file.lines.forEach((line, index) => {
    const lineNumber = index + 1;
    const where = `events-golden.jsonl:${lineNumber}`;
    let event;
    try {
      event = JSON.parse(line);
    } catch (error) {
      fail(`${where}: invalid JSON: ${error.message}`);
      return;
    }
    if (validateEnvelope(event, where, lineNumber)) events.push(event);
  });

  const expectedFile = readTextFile('golden-expected.json');
  let expected;
  try {
    expected = JSON.parse(expectedFile.text);
  } catch (error) {
    fail(`golden-expected.json: invalid JSON: ${error.message}`);
    return;
  }

  const actual = deriveMessages(events);
  const fields = [
    'messages',
    'paired_calls',
    'unmatched_calls',
    'discarded_duplicates',
    'warnings',
  ];
  for (const field of fields) {
    try {
      assert.deepStrictEqual(actual[field], expected[field]);
    } catch {
      fail(`events-golden.jsonl: deriveMessages.${field} != golden-expected.json`);
    }
  }

  console.log(
    `[ok] events-golden.jsonl lines=${file.lines.length} bytes=${file.buffer.length} sha256=${sha256(file.buffer)}`,
  );
  console.log(
    `     messages=${actual.messages.length} paired=${actual.paired_calls.length} unmatched=${actual.unmatched_calls.length} duplicates=${actual.discarded_duplicates.length}`,
  );
  console.log(
    `     role_sequence=${actual.messages.map((message) => message.role).join(',')}`,
  );
  console.log(
    `     unmatched_calls=${actual.unmatched_calls.join(',')} discarded_duplicates=${actual.discarded_duplicates.join(',')}`,
  );
  console.log(
    `     warnings=${actual.warnings.map((warning) => `${warning.kind}:${warning.call_id}`).join(',')}`,
  );
}

/* ------------------------------------------------------------------ */
/* main                                                                */
/* ------------------------------------------------------------------ */

validate10k();
validateCorrupt();
validateGolden();

if (failures.length > 0) {
  console.error(`\n${failures.length} check(s) failed:`);
  for (const failure of failures.slice(0, 50)) console.error(`  - ${failure}`);
  if (failures.length > 50) {
    console.error(`  ... and ${failures.length - 50} more`);
  }
  process.exitCode = 1;
} else {
  console.log('\nALL CHECKS PASSED');
  process.exitCode = 0;
}
