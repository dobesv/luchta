import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createHeldWeight } from './createHeldWeight.ts';

test('held weight is the sum of the holds not yet released', () => {
  const heldWeight = createHeldWeight();
  assert.equal(heldWeight.held(), 0);
  const releaseA = heldWeight.hold(3);
  const releaseB = heldWeight.hold(2);
  assert.equal(heldWeight.held(), 5);
  releaseA();
  releaseA();
  assert.equal(heldWeight.held(), 2);
  releaseB();
  assert.equal(heldWeight.held(), 0);
});

test('two counters share nothing', () => {
  const first = createHeldWeight();
  const second = createHeldWeight();
  first.hold(4);
  assert.equal(second.held(), 0);
});
