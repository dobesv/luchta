import assert from 'node:assert/strict';
import { test } from 'node:test';
import createSubtaskGrants from './createSubtaskGrants.ts';
import { createJobContext } from './jobContext.ts';
import type { RunSubtask, WorkerResponse } from './protocol.ts';

void test('a job context has subtasks only when the run was offered them', () => {
  const signal = new AbortController().signal;
  const legacy = createJobContext('pkg#test', () => {}, signal);
  assert.equal(legacy.subtasks, undefined);
  const offered = createJobContext(
    'pkg#test',
    () => {},
    signal,
    false,
    createSubtaskGrants(),
  );
  assert.ok(offered.subtasks);
});

void test('spawn, grants and done map to the protocol frames', () => {
  const out: WorkerResponse[] = [];
  const grants = createSubtaskGrants();
  const ctx = createJobContext(
    'pkg#test',
    r => out.push(r),
    new AbortController().signal,
    false,
    grants,
  );
  const received: RunSubtask[] = [];
  // A grant that arrives before the handler is registered is kept.
  grants.deliver({ id: 'pkg#test', key: '0', weight: 1, grant: 7 });
  ctx.subtasks?.onGrant(grant => received.push(grant));
  ctx.subtasks?.spawn([
    { key: '0', weight: 1 },
    { key: '1', weight: 4 },
  ]);
  grants.deliver({ id: 'pkg#test', key: '1', weight: 3, grant: 8 });
  ctx.subtasks?.done(received[1]!);
  assert.deepEqual(received, [
    { id: 'pkg#test', key: '0', weight: 1, grant: 7 },
    { id: 'pkg#test', key: '1', weight: 3, grant: 8 },
  ]);
  assert.deepEqual(out, [
    {
      type: 'spawnSubtasks',
      id: 'pkg#test',
      version: 1,
      subtasks: [
        { key: '0', weight: 1 },
        { key: '1', weight: 4 },
      ],
    },
    { type: 'subtaskDone', id: 'pkg#test', key: '1', grant: 8 },
  ]);
});

void test('spawn refuses a repeated key without writing a frame', () => {
  const out: WorkerResponse[] = [];
  const ctx = createJobContext(
    'pkg#test',
    r => out.push(r),
    new AbortController().signal,
    false,
    createSubtaskGrants(),
  );
  assert.throws(
    () =>
      ctx.subtasks?.spawn([
        { key: 'a', weight: 1 },
        { key: 'a', weight: 1 },
      ]),
    /Duplicate subtask key a/,
  );
  ctx.subtasks?.spawn([{ key: 'b', weight: 1 }]);
  assert.throws(
    () => ctx.subtasks?.spawn([{ key: 'b', weight: 1 }]),
    /Duplicate subtask key b/,
  );
  assert.equal(out.length, 1);
});
