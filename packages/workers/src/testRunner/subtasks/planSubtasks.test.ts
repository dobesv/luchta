import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { QueueTask } from '../schedule/QueueTask.ts';
import type { PlannedSubtask } from './PlannedSubtask.ts';
import { planSubtasks } from './planSubtasks.ts';

const unit = (
  label: string,
  kind: string,
  subtaskWeight: number,
): QueueTask<string> => ({
  kind,
  label,
  weight: subtaskWeight,
  subtaskWeight,
  run: async () => label,
});

const shape = (planned: PlannedSubtask<QueueTask<string>>[]) =>
  planned.map(({ key, weight, tasks }) => ({
    key,
    weight,
    files: tasks.map(task => task.label),
  }));

test('without batching every unit is its own subtask at its subtask weight', () => {
  const planned = planSubtasks(
    [unit('a', 'slow', 4), unit('b', 'fast', 1), unit('c', 'other', 1)],
    1,
  );
  assert.deepEqual(shape(planned), [
    { key: '0', weight: 4, files: ['a'] },
    { key: '1', weight: 1, files: ['b'] },
    { key: '2', weight: 1, files: ['c'] },
  ]);
});

test('the subtask weight is used, not the local queue weight', () => {
  const planned = planSubtasks([{ ...unit('a', 'slow', 3), weight: 6 }], 1);
  assert.deepEqual(shape(planned), [{ key: '0', weight: 3, files: ['a'] }]);
});

test('batching groups consecutive weight-1 units of one kind', () => {
  const planned = planSubtasks(
    [
      unit('i', 'slow', 4),
      unit('u1', 'fast', 1),
      unit('u2', 'fast', 1),
      unit('u3', 'fast', 1),
      unit('n1', 'other', 1),
      unit('n2', 'other', 1),
      unit('u4', 'fast', 1),
    ],
    2,
  );
  assert.deepEqual(shape(planned), [
    { key: '0', weight: 4, files: ['i'] },
    { key: '1', weight: 2, files: ['u1', 'u2'] },
    { key: '2', weight: 1, files: ['u3'] },
    { key: '3', weight: 2, files: ['n1', 'n2'] },
    { key: '4', weight: 1, files: ['u4'] },
  ]);
});

test('heavy units never join a batch, even with a large batch size', () => {
  const planned = planSubtasks(
    [
      unit('p', 'slow', 2),
      unit('q', 'slow', 2),
      unit('r', 'slow', 1),
      unit('s', 'slow', 1),
    ],
    8,
  );
  assert.deepEqual(shape(planned), [
    { key: '0', weight: 2, files: ['p'] },
    { key: '1', weight: 2, files: ['q'] },
    { key: '2', weight: 2, files: ['r', 's'] },
  ]);
});

test('units that repeat a path get unique keys', () => {
  const repeated = (weight: number) =>
    Array.from({ length: 5 }, () => unit('src/Button.test.ts', 'fast', weight));
  for (const batchSize of [1, 2, 3]) {
    const keys = planSubtasks(repeated(1), batchSize).map(({ key }) => key);
    assert.equal(new Set(keys).size, keys.length);
  }
  assert.deepEqual(
    planSubtasks(repeated(4), 1).map(({ key }) => key),
    ['0', '1', '2', '3', '4'],
  );
});

// Luchta decodes subtask weights as integers and rejects the whole
// spawnSubtasks frame otherwise, leaving the package waiting for grants that
// never come.
test('integer unit weights give positive integer subtask weights', () => {
  const tasks = [1, 2, 7].flatMap(weight => [
    unit('a', `kind-${weight}`, weight),
    unit('b', `kind-${weight}`, weight),
  ]);
  for (const batchSize of [1, 4]) {
    for (const { weight } of planSubtasks(tasks, batchSize)) {
      assert.ok(Number.isInteger(weight) && weight >= 1, String(weight));
    }
  }
});
