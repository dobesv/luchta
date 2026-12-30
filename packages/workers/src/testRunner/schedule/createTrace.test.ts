import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { after, beforeEach, test } from 'node:test';
import { createTrace } from './createTrace.ts';

const directory = mkdtempSync(path.join(tmpdir(), 'luchta-test-trace-'));
const tracePath = path.join(directory, 'trace.jsonl');

beforeEach(() => rmSync(tracePath, { force: true }));
after(() => rmSync(directory, { recursive: true, force: true }));

const readTrace = (): Record<string, unknown>[] =>
  readFileSync(tracePath, 'utf8')
    .trim()
    .split('\n')
    .map(line => JSON.parse(line) as Record<string, unknown>);

const base = {
  mode: 'local' as const,
  package: 'example-package',
  file: 'src/button.test.ts',
  kind: 'unit',
  weight: 1,
  capacity: 4,
};

test('events use the local-trace format the analysis script reads', () => {
  const trace = createTrace(tracePath);
  const first = {};
  const second = {};
  trace(first, { ...base, event: 'eligible' });
  trace(second, { ...base, event: 'eligible' });
  trace(first, { ...base, event: 'started' });
  trace(first, { ...base, event: 'finished' });
  const events = readTrace();
  assert.deepEqual(
    events.map(event => event.ev),
    ['unit_eligible', 'unit_eligible', 'unit_started', 'unit_finished'],
  );
  for (const event of events) {
    assert.equal(typeof event.t, 'number');
    assert.equal(event.scope, String(process.pid));
    assert.equal(event.weight, 1);
    assert.equal(event.capacity, 4);
  }
  // Same file, different units: ids differ; one unit keeps its id.
  assert.notEqual(events[0]?.unit, events[1]?.unit);
  assert.equal(events[0]?.unit, events[3]?.unit);
});

test('each trace numbers its own units', () => {
  createTrace(tracePath)({}, { ...base, event: 'eligible' });
  createTrace(tracePath)({}, { ...base, event: 'eligible' });
  assert.deepEqual(
    readTrace().map(event => event.unit),
    [`${process.pid}:1`, `${process.pid}:1`],
  );
});

test('subtask mode scopes each granted key as its own queue', () => {
  createTrace(tracePath)(
    {},
    { ...base, event: 'eligible', mode: 'subtask', key: '3' },
  );
  assert.equal(readTrace()[0]?.scope, `${process.pid}:example-package#3`);
});

test('nothing is written without a path', () => {
  for (const unset of [undefined, '']) {
    createTrace(unset)({}, { ...base, event: 'eligible' });
  }
  assert.equal(existsSync(tracePath), false);
});

test('a path that cannot be written is reported once and ignored', context => {
  const write = context.mock.method(process.stderr, 'write', () => true);
  const trace = createTrace(path.join(directory, 'missing', 'trace.jsonl'));
  trace({}, { ...base, event: 'eligible' });
  trace({}, { ...base, event: 'eligible' });
  const messages = write.mock.calls.map(call => String(call.arguments[0]));
  write.mock.restore();
  assert.equal(
    messages.filter(message => message.includes('trace write failed')).length,
    1,
  );
});
