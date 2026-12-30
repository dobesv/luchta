import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  accept,
  done,
  encodeResponse,
  log,
  parseMessage,
  prune,
  reject,
  resolved,
} from './protocol.ts';

void test('encodeResponse emits single-line JSON matching the rust shapes', () => {
  assert.equal(
    encodeResponse(log('pkg#task', 'stdout', 'hello')),
    '{"type":"log","id":"pkg#task","stream":"stdout","line":"hello"}',
  );
  assert.equal(
    encodeResponse(done('pkg#task', 0)),
    '{"type":"done","id":"pkg#task","exitCode":0}',
  );
  assert.equal(
    encodeResponse(resolved('pkg#task', accept())),
    '{"type":"resolved","id":"pkg#task","result":{"decision":"accept"}}',
  );
  assert.ok(!encodeResponse(log('a', 'stderr', 'x')).includes('\n'));
});

void test('done includes optional outputs only when provided', () => {
  assert.equal(
    encodeResponse(done('a', 2, ['dist/**'])),
    '{"type":"done","id":"a","exitCode":2,"outputs":["dist/**"]}',
  );
});

void test('resolve result constructors match the tagged-union JSON', () => {
  assert.deepEqual(prune('skip'), { decision: 'prune', reason: 'skip' });
  assert.deepEqual(prune(), { decision: 'prune' });
  assert.deepEqual(reject('nope'), { decision: 'reject', message: 'nope' });
});

void test('parseMessage parses run and resolveTask, defaulting mode to run', () => {
  const run = parseMessage('{"type":"run","id":"a","command":"build"}');
  assert.equal(run.type, 'run');
  const r = parseMessage(
    '{"type":"resolveTask","id":"a","name":"build","package":"p"}',
  );
  assert.equal(r.type, 'resolveTask');
  assert.equal(r.type === 'resolveTask' ? r.mode : undefined, 'run');
});

void test('parseMessage throws on malformed json', () => {
  assert.throws(() => parseMessage('not json'));
});

void test('run carries inputs and outputs, and modify carries toolVersion', () => {
  const run = parseMessage(
    '{"type":"run","id":"a","command":"build","inputs":["src/**"],"outputs":["dist/**"]}',
  );
  assert.ok(run.type === 'run');
  assert.deepEqual(run.inputs, ['src/**']);
  assert.deepEqual(run.outputs, ['dist/**']);
  const encoded = encodeResponse(
    resolved('t', { decision: 'modify', toolVersion: '1.2.3' }),
  );
  assert.equal(JSON.parse(encoded).result.toolVersion, '1.2.3');
});
