#!/usr/bin/env node
/**
 * WitCode P2 event fixtures - deterministic generator (Node ESM, no deps).
 *
 * Outputs (all in this directory):
 *   events-10k.jsonl        exactly 10,000 session-domain events, seq 1..10000
 *   events-corrupt.jsonl    first 100 events, line 42 intentionally invalid JSON
 *   events-golden.jsonl     31 hand-authored events covering deriveMessages cases
 *   golden-expected.json    machine-readable expected deriveMessages result
 *   golden.md               human-readable explanation of the golden expectation
 *   README.md               file purposes, command, sizes, determinism notes
 *
 * Determinism: every choice comes from a fixed-seed PRNG; timestamps and UUID v7
 * ids are derived from fixed bases and the event sequence number. No Date.now(),
 * no Math.random(), no locale-dependent formatting, no filesystem ordering.
 */

import { createHash } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const OUT_DIR = dirname(fileURLToPath(import.meta.url));
mkdirSync(OUT_DIR, { recursive: true });

const TOTAL_EVENTS = 10_000;
const SESSION_10K = '0199c0f0-0000-7000-8000-000000000001';
const SESSION_GOLDEN = '0199c0f0-0000-7000-8000-0000000000aa';
const BASE_TS_10K = Date.parse('2026-12-06T20:00:00.000Z');
const BASE_TS_GOLDEN = Date.parse('2026-12-06T18:00:00.000Z');
const MISSING_BODY = 'tool result missing (interrupted)';

/* ------------------------------------------------------------------ */
/* deterministic primitives                                            */
/* ------------------------------------------------------------------ */

function mulberry32(seed) {
  let a = seed >>> 0;
  return function next() {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const rng = mulberry32(0x5eed1234);
const pick = (items) => items[Math.floor(rng() * items.length)];
const int = (min, max) => min + Math.floor(rng() * (max - min + 1));

function uuidv7(seq, timestampMs) {
  const tsHex = timestampMs.toString(16).padStart(12, '0').slice(-12);
  const seqHex = seq.toString(16).padStart(18, '0').slice(-18);
  return [
    tsHex.slice(0, 8),
    tsHex.slice(8, 12),
    `7${seqHex.slice(0, 3)}`,
    `8${seqHex.slice(3, 6)}`,
    seqHex.slice(6, 18),
  ].join('-');
}

function turnUuid(n) {
  return `0199c0f0-0000-7000-8000-${n.toString(16).padStart(12, '0').slice(-12)}`;
}

function stepUuid(n) {
  return `0199c0f1-0000-7000-8000-${n.toString(16).padStart(12, '0').slice(-12)}`;
}

/** Raw event spec, before seq/ts/id assignment. */
function S(kind, payload, opts = {}) {
  return {
    kind,
    payload,
    agent_id: opts.agent_id ?? null,
    turn_id: opts.turn_id ?? null,
    step_id: opts.step_id ?? null,
  };
}

function finalize(specs, sessionId, baseTs, nextGap) {
  let clock = baseTs;
  return specs.map((spec, index) => {
    clock += nextGap(index);
    const seq = index + 1;
    return {
      version: 1,
      id: uuidv7(seq, clock),
      session_id: sessionId,
      seq,
      ts: new Date(clock).toISOString(),
      domain: 'session',
      kind: spec.kind,
      agent_id: spec.agent_id,
      turn_id: spec.turn_id,
      step_id: spec.step_id,
      payload: spec.payload,
    };
  });
}

/* ------------------------------------------------------------------ */
/* 10k scenario                                                        */
/* ------------------------------------------------------------------ */

const USER_TEXTS = [
  'Inspect the workspace and report what changed.',
  'Add a small note, then verify the build.',
  'Find the TODO markers in the source tree.',
  'Run the test suite and summarize failures.',
  'Read the manifest and list the entry points.',
  'Check whether the fixture directory is clean.',
];

const ASSISTANT_TEXTS = [
  'I will gather the relevant files first.',
  'Running a few checks in parallel.',
  'Now I will make the change and read it back.',
  'Let me verify the previous result.',
  'Checking the build inputs before editing.',
  'I need one more observation before deciding.',
];

const FINAL_TEXTS = [
  'The requested checks are complete.',
  'I have finished this round of work.',
  'Everything needed for this step is in place.',
  'The workspace inspection is done.',
];

const SHELL_COMMANDS = [
  'cargo test',
  'git status --short',
  'rg TODO src',
  'node --version',
];

let callSeq = 0;
let turnSeq = 0;
let stepSeq = 0;
let approvalSeq = 0;

function makeCall() {
  callSeq += 1;
  const call_id = `call_${String(callSeq).padStart(6, '0')}`;
  const name = pick(['fs_read', 'fs_write', 'fs_list', 'shell_exec', 'search']);

  let args;
  let target_paths;
  if (name === 'fs_read' || name === 'fs_write' || name === 'fs_list') {
    const path = `/fixtures/workspace/${pick([
      'README.md',
      'Cargo.toml',
      'src/main.rs',
      'src/lib.rs',
      'notes.txt',
    ])}`;
    if (name === 'fs_write') {
      args = { path, content: `fixture line ${callSeq}\n` };
    } else {
      args = { path };
    }
    target_paths = [path];
  } else if (name === 'shell_exec') {
    args = { command: pick(SHELL_COMMANDS) };
    target_paths = [];
  } else {
    const path = `/fixtures/workspace/${pick(['src', 'tests'])}`;
    args = { pattern: pick(['TODO', 'unwrap()', 'fixture']), path };
    target_paths = [path];
  }

  return { call_id, name, args, target_paths };
}

function resultBodyFor(call) {
  switch (call.name) {
    case 'fs_read':
      return `contents of ${call.args.path}`;
    case 'fs_write':
      return `wrote ${call.args.content.length} bytes to ${call.args.path}`;
    case 'fs_list':
      return `listing of ${call.args.path}`;
    case 'search':
      return `1 match in ${call.args.path}`;
    default:
      return `command exited 0: ${call.args.command}`;
  }
}

function addTurn(specs) {
  turnSeq += 1;

  const turnId = turnUuid(turnSeq);
  const aborted = turnSeq % 37 === 0;

  if (turnSeq > 1 && turnSeq % 53 === 0) {
    specs.push(S('session/resumed', { from_seq: specs.length }));
  }

  specs.push(S('turn/started', { run_count: turnSeq }, { turn_id: turnId }));

  const rounds = int(2, 4);
  for (let round = 1; round <= rounds; round += 1) {
    stepSeq += 1;
    const stepId = stepUuid(stepSeq);
    const opts = { turn_id: turnId, step_id: stepId };

    specs.push(S('step/started', { round }, opts));
    if (round === 1) {
      specs.push(S('message/user', { text: pick(USER_TEXTS) }, opts));
    }

    const batchSize = int(1, 4);
    const calls = [];
    for (let i = 0; i < batchSize; i += 1) calls.push(makeCall());

    specs.push(
      S(
        'message/assistant',
        {
          text: pick(ASSISTANT_TEXTS),
          tool_calls: calls.map((call) => ({
            call_id: call.call_id,
            name: call.name,
            args: call.args,
          })),
        },
        opts,
      ),
    );

    // Approval is requested once per batch, before the first tool call.
    if (rng() < 0.12) {
      approvalSeq += 1;
      const correlation_id = `approval_${String(approvalSeq).padStart(6, '0')}`;
      specs.push(
        S(
          'approval/asked',
          {
            correlation_id,
            subject: calls[0].name,
            reason: `Policy requires approval before ${calls[0].name}.`,
          },
          opts,
        ),
      );
      specs.push(
        S('approval/decided', { correlation_id, outcome: 'allow' }, opts),
      );
    }

    for (const call of calls) {
      specs.push(
        S(
          'tool/intent',
          {
            call_id: call.call_id,
            name: call.name,
            args: call.args,
            target_paths: call.target_paths,
          },
          opts,
        ),
      );
      specs.push(
        S(
          'tool/call',
          { call_id: call.call_id, name: call.name, args: call.args },
          opts,
        ),
      );

      // A fraction of calls intentionally lose their observation: these are the
      // unmatched batches exercised by deriveMessages tests.
      if (rng() < 0.07) {
        continue;
      }

      const failed = rng() < 0.08;
      const status = failed ? 'error' : 'ok';
      const body = failed
        ? `error: ${call.name} failed for ${call.call_id}`
        : resultBodyFor(call);

      specs.push(
        S(
          'message/tool',
          { call_id: call.call_id, status, body, truncated: false },
          opts,
        ),
      );

      // Duplicate observation: deriveMessages must keep the first and discard
      // this one with a warning.
      if (rng() < 0.04) {
        specs.push(
          S(
            'message/tool',
            {
              call_id: call.call_id,
              status,
              body: `${body} [duplicate observation]`,
              truncated: false,
            },
            opts,
          ),
        );
      }

      specs.push(
        S(
          'tool/result',
          {
            call_id: call.call_id,
            status,
            ...(failed ? { code: 1 } : {}),
            summary: failed ? 'tool failed' : 'tool completed',
            body,
            artifact_refs: [],
          },
          opts,
        ),
      );
    }

    if (aborted && round === rounds) {
      specs.push(S('step/interrupted', { reason: 'fixture_abort' }, opts));
    } else {
      specs.push(S('step/completed', { round }, opts));
    }
  }

  if (!aborted) {
    specs.push(
      S(
        'message/assistant',
        { text: pick(FINAL_TEXTS), tool_calls: [] },
        { turn_id: turnId },
      ),
    );
    specs.push(
      S(
        'turn/completed',
        { status: 'completed', stop_reason: 'end_turn' },
        { turn_id: turnId },
      ),
    );
  } else {
    specs.push(S('turn/aborted', { reason: 'fixture_abort' }, { turn_id: turnId }));
  }

  if (turnSeq % 23 === 0) {
    const from = turnSeq % 46 === 0 ? 'profile-fast' : 'profile-default';
    const to = from === 'profile-default' ? 'profile-fast' : 'profile-default';
    specs.push(S('profile/switching', { from, to }));
    if (turnSeq % 115 === 0) {
      specs.push(
        S('profile/switch_failed', {
          from,
          to,
          diagnostics: 'fixture injected profile validation failure',
        }),
      );
    } else {
      specs.push(S('profile/switched', { from, to }));
    }
  }
}

const raw10k = [];
raw10k.push(
  S('session/created', {
    workspace_key: 'fixture-workspace',
    workspace_path: '/fixtures/workspace',
    profile_id: 'profile-default',
  }),
);
raw10k.push(S('approval/policy', { policy: 'ask_on_write' }));

while (raw10k.length < TOTAL_EVENTS - 1) {
  addTurn(raw10k);
}

const sliced10k = raw10k.slice(0, TOTAL_EVENTS - 1);
sliced10k.push(S('session/closed', { reason: 'fixture_complete' }));

const gapRng = mulberry32(0x0badf00d);
const events10k = finalize(
  sliced10k,
  SESSION_10K,
  BASE_TS_10K,
  () => 150 + Math.floor(gapRng() * 4350),
);

/* ------------------------------------------------------------------ */
/* corrupt fixture: first 100 events with line 42 broken               */
/* ------------------------------------------------------------------ */

const corruptLines = events10k.slice(0, 100).map((event) => JSON.stringify(event));
corruptLines[41] =
  '{"version":1,"id":"00000000-0000-7000-8000-000000000042","seq":42,"ts":';

/* ------------------------------------------------------------------ */
/* golden fixture: hand-authored, fixed sequence                       */
/* ------------------------------------------------------------------ */

const GOLDEN_TURN = turnUuid(1);
const GOLDEN_STEP = stepUuid(1);
const gopts = { turn_id: GOLDEN_TURN, step_id: GOLDEN_STEP };

function callSpec(call_id, name, args, target_paths) {
  return { call_id, name, args, target_paths };
}

const goldCalls = {
  c1: callSpec('call_0001', 'fs_list', { path: '/fixtures/workspace' }, [
    '/fixtures/workspace',
  ]),
  c2: callSpec(
    'call_0002',
    'fs_stat',
    { path: '/fixtures/workspace/README.md' },
    ['/fixtures/workspace/README.md'],
  ),
  c3: callSpec(
    'call_0003',
    'fs_read',
    { path: '/fixtures/workspace/Cargo.toml' },
    ['/fixtures/workspace/Cargo.toml'],
  ),
  c4: callSpec(
    'call_0004',
    'fs_write',
    {
      path: '/fixtures/workspace/notes.txt',
      content: 'hello\n',
    },
    ['/fixtures/workspace/notes.txt'],
  ),
  c5: callSpec(
    'call_0005',
    'fs_read',
    { path: '/fixtures/workspace/notes.txt' },
    ['/fixtures/workspace/notes.txt'],
  ),
  c6: callSpec(
    'call_0006',
    'search',
    { pattern: 'TODO', path: '/fixtures/workspace' },
    ['/fixtures/workspace'],
  ),
  c7: callSpec('call_0007', 'shell_exec', { command: 'cargo test' }, []),
  c8: callSpec(
    'call_0008',
    'fs_read',
    { path: '/fixtures/workspace/README.md' },
    ['/fixtures/workspace/README.md'],
  ),
  c9: callSpec('call_0009', 'shell_exec', { command: 'git status' }, []),
};

function assistantToolCalls(calls) {
  return calls.map((call) => ({
    call_id: call.call_id,
    name: call.name,
    args: call.args,
  }));
}

const goldenSpecs = [
  S('session/created', {
    workspace_key: 'golden-workspace',
    workspace_path: '/fixtures/workspace',
    profile_id: 'profile-default',
  }),
  S('turn/started', { run_count: 1 }, { turn_id: GOLDEN_TURN }),
  S('step/started', { round: 1 }, gopts),
  S(
    'approval/asked',
    {
      correlation_id: 'approval_000001',
      subject: 'fs_list',
      reason: 'Read-only listing requires approval in this scenario.',
    },
    gopts,
  ),
  S(
    'approval/decided',
    { correlation_id: 'approval_000001', outcome: 'allow' },
    gopts,
  ),
  S(
    'message/user',
    { text: 'Inspect the workspace, then make a small note.' },
    gopts,
  ),
  S(
    'message/assistant',
    {
      text: 'I will list the workspace.',
      tool_calls: assistantToolCalls([goldCalls.c1]),
    },
    gopts,
  ),
  S(
    'tool/intent',
    {
      call_id: goldCalls.c1.call_id,
      name: goldCalls.c1.name,
      args: goldCalls.c1.args,
      target_paths: goldCalls.c1.target_paths,
    },
    gopts,
  ),
  S(
    'tool/call',
    {
      call_id: goldCalls.c1.call_id,
      name: goldCalls.c1.name,
      args: goldCalls.c1.args,
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c1.call_id,
      status: 'ok',
      body: '/fixtures/workspace:\nREADME.md\nCargo.toml',
      truncated: false,
    },
    gopts,
  ),
  S(
    'tool/result',
    {
      call_id: goldCalls.c1.call_id,
      status: 'ok',
      summary: 'listed workspace',
      body: '/fixtures/workspace:\nREADME.md\nCargo.toml',
      artifact_refs: [],
    },
    gopts,
  ),
  S('profile/switching', { from: 'profile-default', to: 'profile-fast' }),
  S('profile/switched', { from: 'profile-default', to: 'profile-fast' }),
  S(
    'message/assistant',
    {
      text: 'Two checks in parallel.',
      tool_calls: assistantToolCalls([goldCalls.c2, goldCalls.c3]),
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c2.call_id,
      status: 'ok',
      body: 'README.md 1.2 KiB',
      truncated: false,
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c3.call_id,
      status: 'ok',
      body: '[package]\nname = "fixture"',
      truncated: false,
    },
    gopts,
  ),
  S(
    'message/assistant',
    {
      text: 'Writing and reading back.',
      tool_calls: assistantToolCalls([goldCalls.c4, goldCalls.c5]),
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c4.call_id,
      status: 'ok',
      body: 'wrote 6 bytes',
      truncated: false,
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c4.call_id,
      status: 'ok',
      body: 'wrote 6 bytes (duplicate observation)',
      truncated: false,
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c5.call_id,
      status: 'ok',
      body: 'hello\n',
      truncated: false,
    },
    gopts,
  ),
  S(
    'message/assistant',
    {
      text: 'One more check and a long command.',
      tool_calls: assistantToolCalls([goldCalls.c6, goldCalls.c7]),
    },
    gopts,
  ),
  S(
    'message/tool',
    {
      call_id: goldCalls.c6.call_id,
      status: 'ok',
      body: '1 match: line 12',
      truncated: false,
    },
    gopts,
  ),
  S(
    'message/assistant',
    { text: 'Interrupted by a new assistant message.', tool_calls: [] },
    gopts,
  ),
  S('message/user', { text: 'Please summarize instead.' }, gopts),
  S(
    'message/assistant',
    {
      text: 'Reading the summary.',
      tool_calls: assistantToolCalls([goldCalls.c8]),
    },
    gopts,
  ),
  S('message/user', { text: 'Stop.' }, gopts),
  S('message/assistant', { text: 'Okay, stopping.', tool_calls: [] }, gopts),
  S(
    'message/assistant',
    {
      text: 'One last command before closing.',
      tool_calls: assistantToolCalls([goldCalls.c9]),
    },
    gopts,
  ),
  S('step/completed', { round: 1 }, gopts),
  S(
    'turn/completed',
    { status: 'completed', stop_reason: 'end_turn' },
    { turn_id: GOLDEN_TURN },
  ),
  S('session/closed', { reason: 'fixture_complete' }),
];

const eventsGolden = finalize(
  goldenSpecs,
  SESSION_GOLDEN,
  BASE_TS_GOLDEN,
  () => 1000,
);

/* ------------------------------------------------------------------ */
/* golden expectation (hand-authored, independent of validator logic)  */
/* ------------------------------------------------------------------ */

const goldenExpected = {
  messages: [
    {
      role: 'user',
      content: 'Inspect the workspace, then make a small note.',
    },
    {
      role: 'assistant',
      content: 'I will list the workspace.',
      tool_calls: [
        {
          call_id: 'call_0001',
          name: 'fs_list',
          args: { path: '/fixtures/workspace' },
        },
      ],
    },
    {
      role: 'tool',
      tool_call_id: 'call_0001',
      content: '/fixtures/workspace:\nREADME.md\nCargo.toml',
    },
    {
      role: 'assistant',
      content: 'Two checks in parallel.',
      tool_calls: [
        {
          call_id: 'call_0002',
          name: 'fs_stat',
          args: { path: '/fixtures/workspace/README.md' },
        },
        {
          call_id: 'call_0003',
          name: 'fs_read',
          args: { path: '/fixtures/workspace/Cargo.toml' },
        },
      ],
    },
    {
      role: 'tool',
      tool_call_id: 'call_0002',
      content: 'README.md 1.2 KiB',
    },
    {
      role: 'tool',
      tool_call_id: 'call_0003',
      content: '[package]\nname = "fixture"',
    },
    {
      role: 'assistant',
      content: 'Writing and reading back.',
      tool_calls: [
        {
          call_id: 'call_0004',
          name: 'fs_write',
          args: {
            path: '/fixtures/workspace/notes.txt',
            content: 'hello\n',
          },
        },
        {
          call_id: 'call_0005',
          name: 'fs_read',
          args: { path: '/fixtures/workspace/notes.txt' },
        },
      ],
    },
    {
      role: 'tool',
      tool_call_id: 'call_0004',
      content: 'wrote 6 bytes',
    },
    {
      role: 'tool',
      tool_call_id: 'call_0005',
      content: 'hello\n',
    },
    {
      role: 'assistant',
      content: 'One more check and a long command.',
      tool_calls: [
        {
          call_id: 'call_0006',
          name: 'search',
          args: { pattern: 'TODO', path: '/fixtures/workspace' },
        },
        {
          call_id: 'call_0007',
          name: 'shell_exec',
          args: { command: 'cargo test' },
        },
      ],
    },
    {
      role: 'tool',
      tool_call_id: 'call_0006',
      content: '1 match: line 12',
    },
    {
      role: 'tool',
      tool_call_id: 'call_0007',
      content: MISSING_BODY,
    },
    {
      role: 'assistant',
      content: 'Interrupted by a new assistant message.',
    },
    {
      role: 'user',
      content: 'Please summarize instead.',
    },
    {
      role: 'assistant',
      content: 'Reading the summary.',
      tool_calls: [
        {
          call_id: 'call_0008',
          name: 'fs_read',
          args: { path: '/fixtures/workspace/README.md' },
        },
      ],
    },
    {
      role: 'tool',
      tool_call_id: 'call_0008',
      content: MISSING_BODY,
    },
    {
      role: 'user',
      content: 'Stop.',
    },
    {
      role: 'assistant',
      content: 'Okay, stopping.',
    },
    {
      role: 'assistant',
      content: 'One last command before closing.',
      tool_calls: [
        {
          call_id: 'call_0009',
          name: 'shell_exec',
          args: { command: 'git status' },
        },
      ],
    },
    {
      role: 'tool',
      tool_call_id: 'call_0009',
      content: MISSING_BODY,
    },
  ],
  paired_calls: [
    'call_0001',
    'call_0002',
    'call_0003',
    'call_0004',
    'call_0005',
    'call_0006',
  ],
  unmatched_calls: ['call_0007', 'call_0008', 'call_0009'],
  discarded_duplicates: ['call_0004'],
  warnings: [
    { kind: 'duplicate_observation', call_id: 'call_0004' },
    { kind: 'batch_interrupted', call_id: 'call_0007' },
    { kind: 'batch_interrupted', call_id: 'call_0008' },
    { kind: 'batch_unterminated', call_id: 'call_0009' },
  ],
};

/* ------------------------------------------------------------------ */
/* serialization                                                       */
/* ------------------------------------------------------------------ */

function jsonl(events) {
  return `${events.map((event) => JSON.stringify(event)).join('\n')}\n`;
}

function sha256(buffer) {
  return createHash('sha256').update(buffer).digest('hex');
}

function countLines(text) {
  return text.endsWith('\n') ? text.slice(0, -1).split('\n').length : text.split('\n').length;
}

const events10kText = jsonl(events10k);
const corruptText = `${corruptLines.join('\n')}\n`;
const goldenText = jsonl(eventsGolden);
const expectedText = `${JSON.stringify(goldenExpected, null, 2)}\n`;

const writes = [
  ['events-10k.jsonl', events10kText],
  ['events-corrupt.jsonl', corruptText],
  ['events-golden.jsonl', goldenText],
  ['golden-expected.json', expectedText],
];
const written = [];
for (const [name, text] of writes) {
  const buffer = Buffer.from(text, 'utf8');
  writeFileSync(join(OUT_DIR, name), buffer);
  written.push({ name, buffer, lines: countLines(text) });
}

/* ------------------------------------------------------------------ */
/* golden.md                                                           */
/* ------------------------------------------------------------------ */

const roleSequence = goldenExpected.messages.map((message) => message.role).join(', ');
const messageLines = goldenExpected.messages.map((message, index) => {
  if (message.role === 'assistant') {
    const calls = message.tool_calls
      ? ` tool_calls=[${message.tool_calls.map((call) => call.call_id).join(', ')}]`
      : ' tool_calls=[]';
    return `${index + 1}. assistant${calls}: ${JSON.stringify(message.content)}`;
  }
  if (message.role === 'tool') {
    return `${index + 1}. tool ${message.tool_call_id}: ${JSON.stringify(message.content)}`;
  }
  return `${index + 1}. user: ${JSON.stringify(message.content)}`;
});
const warningLines = goldenExpected.warnings.map(
  (warning) => `- \`${warning.kind}\` / \`${warning.call_id}\``,
);

const eventTable = [
  '| seq | kind | 说明 |',
  '| ---: | --- | --- |',
  '| 1 | session/created | 会话元数据，deriveMessages 忽略 |',
  '| 2 | turn/started | 忽略 |',
  '| 3 | step/started | 忽略 |',
  '| 4 | approval/asked | 忽略 |',
  '| 5 | approval/decided | 忽略 |',
  '| 6 | message/user | 用户消息 1 |',
  '| 7 | message/assistant | tool_calls=[call_0001]，正常单调用批次 |',
  '| 8 | tool/intent | 忽略 |',
  '| 9 | tool/call | 忽略 |',
  '| 10 | message/tool | call_0001 结果，正常配对 |',
  '| 11 | tool/result | 忽略 |',
  '| 12 | profile/switching | 忽略 |',
  '| 13 | profile/switched | 忽略 |',
  '| 14 | message/assistant | tool_calls=[call_0002, call_0003]，双调用批次 |',
  '| 15 | message/tool | call_0002 结果 |',
  '| 16 | message/tool | call_0003 结果，批次完整 |',
  '| 17 | message/assistant | tool_calls=[call_0004, call_0005] |',
  '| 18 | message/tool | call_0004 首条结果，保留 |',
  '| 19 | message/tool | call_0004 重复结果，丢弃并告警 |',
  '| 20 | message/tool | call_0005 结果，批次完整 |',
  '| 21 | message/assistant | tool_calls=[call_0006, call_0007] |',
  '| 22 | message/tool | call_0006 结果 |',
  '| 23 | message/assistant | 无 tool_calls；打断 call_0007 的待定批次 |',
  '| 24 | message/user | 用户消息 2；此时无待定批次 |',
  '| 25 | message/assistant | tool_calls=[call_0008] |',
  '| 26 | message/user | 用户消息 3；打断 call_0008 的待定批次 |',
  '| 27 | message/assistant | 无 tool_calls |',
  '| 28 | message/assistant | tool_calls=[call_0009]，末尾未完成批次 |',
  '| 29 | step/completed | 忽略 |',
  '| 30 | turn/completed | 忽略 |',
  '| 31 | session/closed | 忽略；流结束时结算 call_0009 |',
];

const goldenMd = [
  '# Golden fixture：deriveMessages v0 对照',
  '',
  '本文件是 `events-golden.jsonl` 的人工说明，供 P2 Rust 测试对照。',
  '`events-golden.jsonl` 共 31 行，seq 1..31；只有 `message/user`、`message/assistant`、',
  '`message/tool` 参与投影，`tool/*`、`approval/*`、`profile/*`、`step/*`、`turn/*`',
  '和 `session/*` 全部忽略。',
  '',
  '## 事件序列与测试意图',
  '',
  ...eventTable,
  '',
  '## 期望结果（deriveMessages v0）',
  '',
  `- messages：**${goldenExpected.messages.length}** 条`,
  `- 成功配对：**${goldenExpected.paired_calls.length}** 个（${goldenExpected.paired_calls.join(', ')}）`,
  `- unmatched_calls：**[${goldenExpected.unmatched_calls.map((id) => `\`${id}\``).join(', ')}]**（按首次缺失顺序）`,
  `- 丢弃的重复 observation：**[${goldenExpected.discarded_duplicates.map((id) => `\`${id}\``).join(', ')}]**（seq 19 的第二条 call_0004 结果）`,
  `- warnings：**${goldenExpected.warnings.length}** 条`,
  ...warningLines,
  '',
  '解释：',
  '',
  '- `call_0007`：seq 23 的新 assistant 消息在结果到达前出现，按批次原子性规则立即补 `status=error`',
  '  的合成 tool 消息（正文固定为 `tool result missing (interrupted)`），并告警。',
  '- `call_0008`：seq 26 的 user 消息在结果到达前出现，同样补合成结果并告警。',
  '- `call_0009`：流结束时批次仍未完成，补合成结果并告警 `batch_unterminated`。',
  '- `call_0004`：seq 19 是同一 `call_id` 的重复 observation；只保留 seq 18 的第一条，',
  '  重复条目丢弃并告警，不进入 messages。',
  '- 批次原子性：每个 assistant 消息之后的 tool 消息必须连续输出；新 user/assistant 消息',
  '  会先结算上一批次的缺失结果，再输出新消息。',
  '',
  '## 期望角色序列',
  '',
  '```',
  roleSequence,
  '```',
  '',
  '## 期望消息明细',
  '',
  '```text',
  ...messageLines,
  '```',
  '',
  '## 机器可读对照',
  '',
  '`golden-expected.json` 提供同目录下的精确对照，顶层字段：',
  '',
  '- `messages`：参考投影结果（role/content/tool_call_id/tool_calls）',
  '- `paired_calls`：拿到真实结果的 call_id，按事件顺序',
  '- `unmatched_calls`：缺失结果并被合成 error tool 消息的 call_id',
  '- `discarded_duplicates`：被丢弃的重复 observation call_id',
  '- `warnings`：`{kind, call_id}` 列表',
  '',
  '这是测试参考形状，不是 Rust 结构体的序列化契约；P2 实现可保持字段语义一致、',
  '类型名不同。',
  '',
];
const goldenMdText = `${goldenMd.join('\n')}\n`;

writeFileSync(join(OUT_DIR, 'golden.md'), Buffer.from(goldenMdText, 'utf8'));

/* ------------------------------------------------------------------ */
/* README.md                                                           */
/* ------------------------------------------------------------------ */

const fileRows = written.map(({ name, buffer, lines }) => {
  const purpose = {
    'events-10k.jsonl': '10k 事件重放/写入/投影测试',
    'events-corrupt.jsonl': '损坏事件占位测试；第 42 行 JSON 非法',
    'events-golden.jsonl': 'deriveMessages 黄金用例输入',
    'golden-expected.json': '黄金用例期望投影（机器可读）',
  }[name];
  return `| \`${name}\` | ${lines} | ${buffer.length} | \`${sha256(buffer)}\` | ${purpose} |`;
});

const goldenMdBuffer = Buffer.from(goldenMdText, 'utf8');
fileRows.push(
  `| \`golden.md\` | ${countLines(goldenMdText)} | ${goldenMdBuffer.length} | \`${sha256(goldenMdBuffer)}\` | 黄金用例文字说明 |`,
);

const readme = [
  '# P2 事件 fixture（确定性）',
  '',
  '本目录的数据文件由 `generate.mjs` 生成；`generate.mjs` 与 `validate.mjs` 是脚本，',
  '仅使用 Node 内置模块，不联网、不安装依赖。',
  '',
  '## 生成与自测',
  '',
  '在仓库根目录执行：',
  '',
  '```bash',
  'node tmp/p2/fixtures/generate.mjs',
  'node tmp/p2/fixtures/validate.mjs',
  '```',
  '',
  '`validate.mjs` 通过时退出码为 0；任何校验失败会打印错误并以非零退出。',
  '',
  '## 文件',
  '',
  `| 文件 | 行数 | 字节 | sha256 | 用途 |`,
  '| --- | ---: | ---: | --- | --- |',
  ...fileRows,
  '',
  '`events-10k.jsonl` 的场景包含：会话创建、多轮 turn/step、用户消息、带 `tool_calls`',
  '的 assistant 消息、`tool/intent` + `tool/call` + `message/tool` + `tool/result` 完整工具批次、',
  '故意缺失结果的批次（unmatched 投影）、重复 observation、审批、profile 切换、',
  '会话恢复与中断 turn；kind/domain 全部来自 decision 0002 的 session 域闭集。',
  '',
  '`events-corrupt.jsonl` 是 `events-10k.jsonl` 的前 100 个事件，仅把第 42 行替换为',
  '截断的非法 JSON，用于验证“损坏事件产生内存占位且后续事件仍可读”。',
  '',
  '`events-10k.jsonl` 固定在第 9999 个事件后追加 `session/closed`，因此末尾可能停在',
  '某个工具批次中途；这正好覆盖“流结束时仍有未完成批次”的投影路径。',
  '',
  '`events-golden.jsonl` 是手工构造的 31 行序列，期望结果见 `golden.md` 与',
  '`golden-expected.json`。',
  '',
  '## 确定性',
  '',
  '- 所有场景选择使用固定种子 PRNG（mulberry32, seed `0x5eed1234`），不使用 `Math.random()`。',
  '- 时间戳从固定 UTC 基准（10k：`2026-12-06T20:00:00.000Z`；golden：',
  '  `2026-12-06T18:00:00.000Z`）按固定 PRNG 间隔递增（gap seed `0x0badf00d`），',
  '  不使用 `Date.now()`。',
  '- `id` 为 UUID v7 形态，时间戳部分来自事件时间，随机部分来自事件 `seq`，因此唯一且可复现。',
  '- 输出使用 `JSON.stringify` 的稳定属性插入顺序与 `\\n` 行尾，无 locale 相关格式化。',
  '- 重复运行生成器，所有文件的字节与 sha256 完全一致。',
  '',
];
const readmeText = `${readme.join('\n')}\n`;
writeFileSync(join(OUT_DIR, 'README.md'), Buffer.from(readmeText, 'utf8'));

/* ------------------------------------------------------------------ */
/* console summary                                                     */
/* ------------------------------------------------------------------ */

function summarize(events) {
  const kindCounts = Object.create(null);
  const callToBatch = new Map();
  const batches = [];
  const seenResults = new Set();
  let duplicates = 0;

  for (const event of events) {
    kindCounts[event.kind] = (kindCounts[event.kind] ?? 0) + 1;
    if (event.kind === 'message/assistant') {
      const toolCalls = event.payload.tool_calls;
      if (toolCalls.length > 0) {
        const batch = {
          callIds: toolCalls.map((call) => call.call_id),
          results: new Set(),
        };
        batches.push(batch);
        for (const call of toolCalls) {
          callToBatch.set(call.call_id, batch);
        }
      }
    } else if (event.kind === 'message/tool') {
      const callId = event.payload.call_id;
      if (seenResults.has(callId)) {
        duplicates += 1;
      } else {
        seenResults.add(callId);
        callToBatch.get(callId).results.add(callId);
      }
    }
  }

  const complete = batches.filter(
    (batch) => batch.results.size === batch.callIds.length,
  ).length;
  const missing = batches.reduce(
    (total, batch) => total + batch.callIds.length - batch.results.size,
    0,
  );

  return {
    turns: kindCounts['turn/started'] ?? 0,
    batches: batches.length,
    complete,
    incomplete: batches.length - complete,
    missing,
    duplicates,
    approvals: kindCounts['approval/asked'] ?? 0,
    aborts: kindCounts['turn/aborted'] ?? 0,
    profileSwitches: kindCounts['profile/switching'] ?? 0,
  };
}

const summary = summarize(events10k);

console.log('generated P2 fixtures in', OUT_DIR);
for (const { name, buffer, lines } of written) {
  console.log(`  ${name}: ${lines} lines, ${buffer.length} bytes, sha256=${sha256(buffer)}`);
}
console.log(
  `  golden.md: ${countLines(goldenMdText)} lines, ${goldenMdBuffer.length} bytes, sha256=${sha256(goldenMdBuffer)}`,
);
console.log(
  `  scenario: turns=${summary.turns} batches=${summary.batches} complete=${summary.complete} incomplete=${summary.incomplete} missing=${summary.missing} duplicates=${summary.duplicates} approvals=${summary.approvals} aborts=${summary.aborts} profile_switches=${summary.profileSwitches}`,
);
