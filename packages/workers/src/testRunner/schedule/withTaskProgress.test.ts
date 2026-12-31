import assert from 'node:assert/strict';
import { test } from 'node:test';
import { withTaskProgress } from './withTaskProgress.ts';
import type { TaskProgress } from '../../runtime/protocol.ts';

test('withTaskProgress emits absolute snapshots at file boundaries', async () => {
  const snapshots: TaskProgress[] = [];
  let resolveFirst!: (value: string) => void;
  const first = new Promise<string>(resolve => {
    resolveFirst = resolve;
  });
  let rejectSecond!: (reason: Error) => void;
  const second = new Promise<string>((_resolve, reject) => {
    rejectSecond = reject;
  });
  const task = { kind: 'unit', weight: 1, subtaskWeight: 1 };
  const tasks = withTaskProgress(
    [
      { ...task, label: 'a.test.ts', run: () => first },
      { ...task, run: () => second },
    ],
    snapshot => snapshots.push(snapshot),
  );
  assert.equal(tasks[0]?.label, 'a.test.ts');

  const firstRun = tasks[0].run();
  const secondRun = tasks[1]!.run();
  resolveFirst('first');
  assert.equal(await firstRun, 'first');
  rejectSecond(new Error('second failed'));
  await assert.rejects(secondRun, /second failed/);

  assert.deepEqual(snapshots, [
    { completed: 0, skipped: 0, running: 0, pending: 2 },
    { completed: 0, skipped: 0, running: 1, pending: 1 },
    { completed: 0, skipped: 0, running: 2, pending: 0 },
    { completed: 1, skipped: 0, running: 1, pending: 0 },
    { completed: 2, skipped: 0, running: 0, pending: 0 },
  ]);
});
