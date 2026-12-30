import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import {
  encodeResponse,
  parseMessage,
  spawnSubtasks,
  subtaskDone,
  subtasksOffered,
  type RunSubtask,
  type WorkerRequest,
  type WorkerResponse,
} from './protocol.ts';

// The Rust crate's subtask protocol fixtures, read in place: one compact JSON
// line plus a trailing newline each.
const fixtureDir = path.join(
  import.meta.dirname,
  '../../../../crates/luchta-worker/tests/fixtures/subtasks',
);

const fixture = (name: string): string =>
  readFileSync(path.join(fixtureDir, `${name}.json`), 'utf8');

const line = (text: string): string => `${text}\n`;

void test('every fixture re-encodes to its own bytes', () => {
  const names = readdirSync(fixtureDir).filter(name => name.endsWith('.json'));
  assert.equal(names.length, 11);
  for (const name of names) {
    const bytes = readFileSync(path.join(fixtureDir, name), 'utf8');
    assert.equal(line(JSON.stringify(JSON.parse(bytes))), bytes, name);
  }
});

void test('an offered run carries the engine subtask protocol version', () => {
  const message = parseMessage(fixture('run-request-offer'));
  assert.deepEqual(message, {
    type: 'run',
    id: 'pkg#build',
    command: 'tsc -b',
    cwd: '/repo/pkg',
    env: { NODE_ENV: 'production' },
    subtasks: 1,
  });
  assert.equal(subtasksOffered(message as WorkerRequest), true);
});

void test('a legacy run is not offered subtasks', () => {
  const message = parseMessage(fixture('run-request-legacy'));
  assert.equal(message.type, 'run');
  assert.equal('subtasks' in message, false);
  assert.equal(subtasksOffered(message as WorkerRequest), false);
});

void test('a later engine offering a higher version still gets version 1', () => {
  const offer = (subtasks: unknown): boolean =>
    subtasksOffered({ id: 'a', command: 'x', subtasks } as WorkerRequest);
  assert.equal(offer(2), true);
  const versionTwo = parseMessage(fixture('run-request-offer-v2'));
  assert.equal((versionTwo as WorkerRequest).subtasks, 2);
  assert.equal(subtasksOffered(versionTwo as WorkerRequest), true);
  const spawn = spawnSubtasks('pkg#build', []);
  assert.equal(spawn.type === 'spawnSubtasks' && spawn.version, 1);
  assert.equal(offer(0), false);
  assert.equal(offer(true), false);
  assert.equal(offer(1.5), false);
  assert.equal(offer(null), false);
});

void test('runSubtask parses into the grant fields', () => {
  assert.deepEqual(parseMessage(fixture('run-subtask')), {
    type: 'runSubtask',
    id: 'pkg#build',
    key: 'project-b',
    weight: 3,
    grant: 42,
  });
});

void test('the version 2 held-run frames match their fixtures', () => {
  assert.deepEqual(parseMessage(fixture('resume-run')), {
    type: 'resumeRun',
    id: 'pkg#build',
  });
  const held: WorkerResponse = { type: 'runHeld', id: 'pkg#build' };
  const ready: WorkerResponse = { type: 'runReady', id: 'pkg#build' };
  assert.equal(line(encodeResponse(held)), fixture('run-held'));
  assert.equal(line(encodeResponse(ready)), fixture('run-ready'));
});

void test('spawnSubtasks encodes to the fixture bytes, version included', () => {
  assert.equal(
    line(
      encodeResponse(
        spawnSubtasks('pkg#build', [
          { key: 'project-a', weight: 1 },
          { key: 'project-b', weight: 3 },
        ]),
      ),
    ),
    fixture('spawn-subtasks'),
  );
  // The engine rejects this shape; the runtime never writes it.
  assert.equal(
    'version' in JSON.parse(fixture('spawn-subtasks-no-version')),
    false,
  );
});

void test('subtaskDone echoes the runSubtask grant as the fixture bytes', () => {
  const grant = parseMessage(fixture('run-subtask')) as RunSubtask;
  assert.equal(
    line(encodeResponse(subtaskDone(grant))),
    fixture('subtask-done'),
  );
});

void test('the largest grant token survives the round trip exactly', () => {
  const grant = parseMessage(fixture('run-subtask-max-grant')) as RunSubtask;
  assert.equal(grant.grant, Number.MAX_SAFE_INTEGER);
  assert.equal(
    line(encodeResponse(subtaskDone(grant))),
    line(
      '{"type":"subtaskDone","id":"pkg#build","key":"project-b","grant":9007199254740991}',
    ),
  );
});
