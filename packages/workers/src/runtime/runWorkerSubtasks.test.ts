import assert from 'node:assert/strict';
import { test } from 'node:test';
import driveSubtaskWorker from './testing/driveSubtaskWorker.ts';
import type { RunSubtask } from './protocol.ts';
import type { Worker } from './worker.ts';

void test('runSubtask grants reach the run that announced the key', async () => {
  const grants: Record<string, RunSubtask[]> = { a: [], b: [] };
  const worker: Worker = {
    run: (req, ctx) =>
      new Promise(resolve => {
        const subtasks = ctx.subtasks;
        assert.ok(subtasks);
        subtasks.onGrant(grant => {
          grants[req.id]?.push(grant);
          subtasks.done(grant);
          resolve(0);
        });
        subtasks.spawn([{ key: `${req.id}-k`, weight: 2 }]);
      }),
  };
  const frames = await driveSubtaskWorker(worker, [
    '{"type":"run","id":"a","command":"x","subtasks":1}',
    '{"type":"run","id":"b","command":"x","subtasks":1}',
  ]);
  assert.deepEqual(grants, {
    a: [{ id: 'a', key: 'a-k', weight: 2, grant: 1 }],
    b: [{ id: 'b', key: 'b-k', weight: 2, grant: 2 }],
  });
  assert.deepEqual(
    frames.filter(frame => frame.id === 'a'),
    [
      {
        type: 'spawnSubtasks',
        id: 'a',
        version: 1,
        subtasks: [{ key: 'a-k', weight: 2 }],
      },
      { type: 'subtaskDone', id: 'a', key: 'a-k', grant: 1 },
      { type: 'done', id: 'a', exitCode: 0 },
    ],
  );
});

void test('a legacy run gets no subtask API', async () => {
  let offered: boolean | undefined;
  const worker: Worker = {
    run: (_req, ctx) => {
      offered = ctx.subtasks !== undefined;
      return Promise.resolve(0);
    },
  };
  await driveSubtaskWorker(worker, ['{"type":"run","id":"a","command":"x"}']);
  assert.equal(offered, false);
});

void test('stray runSubtask, resumeRun and unknown message types are not answered', async t => {
  const worker: Worker = { run: () => Promise.resolve(0) };
  const stderr = t.mock.method(process.stderr, 'write', () => true);
  const frames = await driveSubtaskWorker(
    worker,
    ['{"type":"run","id":"a","command":"x"}'],
    {
      extraLines: [
        '{"type":"runSubtask","id":"ghost","key":"k","weight":1,"grant":5}',
        '{"type":"resumeRun","id":"a"}',
        '{"type":"somethingNew","id":"a"}',
      ],
    },
  );
  assert.deepEqual(frames, [{ type: 'done', id: 'a', exitCode: 0 }]);
  const logged = stderr.mock.calls.map(call => String(call.arguments[0]));
  assert.ok(
    logged.includes(
      "luchta worker: ignoring resumeRun for a: the run isn't held\n",
    ),
    logged.join(''),
  );
});

void test('a legacy boolean offer gets no subtask API', async () => {
  let offered: boolean | undefined;
  const worker: Worker = {
    run: (_req, ctx) => {
      offered = ctx.subtasks !== undefined;
      return Promise.resolve(0);
    },
  };
  await driveSubtaskWorker(worker, [
    '{"type":"run","id":"a","command":"x","subtasks":true}',
  ]);
  assert.equal(offered, false);
});

void test('subtask frames a run sends after its done are dropped', async () => {
  let late: (() => void) | undefined;
  const worker: Worker = {
    run: (_req, ctx) =>
      new Promise(resolve => {
        const subtasks = ctx.subtasks;
        assert.ok(subtasks);
        subtasks.onGrant(grant => {
          late = () => subtasks.done(grant);
          resolve(0);
        });
        subtasks.spawn([{ key: 'k', weight: 1 }]);
      }),
  };
  const frames = await driveSubtaskWorker(worker, [
    '{"type":"run","id":"a","command":"x","subtasks":1}',
  ]);
  late?.();
  assert.deepEqual(
    frames.map(frame => frame.type),
    ['spawnSubtasks', 'done'],
  );
});
