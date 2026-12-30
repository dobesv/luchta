import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runWithinWeight } from './runWithinWeight.ts';

test('settles every thunk in order with at most the limit running', async () => {
  let active = 0;
  let peak = 0;
  const boom = new Error('boom');
  const thunk = (value: number) => async () => {
    active += 1;
    peak = Math.max(peak, active);
    await new Promise(resolve => setImmediate(resolve));
    active -= 1;
    if (value === 1) {
      throw boom;
    }
    return value;
  };
  const settled = await runWithinWeight([0, 1, 2, 3, 4].map(thunk), 2);
  assert.equal(peak, 2);
  assert.deepEqual(settled, [
    { status: 'fulfilled', value: 0 },
    { status: 'rejected', reason: boom },
    { status: 'fulfilled', value: 2 },
    { status: 'fulfilled', value: 3 },
    { status: 'fulfilled', value: 4 },
  ]);
});

test('no thunks settle to nothing', async () => {
  assert.deepEqual(await runWithinWeight([], 3), []);
});
