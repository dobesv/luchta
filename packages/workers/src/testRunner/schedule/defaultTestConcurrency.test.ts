import assert from 'node:assert/strict';
import { test } from 'node:test';
import { defaultTestConcurrency } from './defaultTestConcurrency.ts';

const gib = 1024 ** 3;

test('takes the scarcer of spare CPUs and 2 GiB slots, as an integer', () => {
  assert.equal(defaultTestConcurrency(64, 123.77 * gib), 61);
  assert.equal(defaultTestConcurrency(8, 64 * gib), 7);
  assert.equal(defaultTestConcurrency(64, 15.5 * gib), 7);
});

test('is never below 4', () => {
  assert.equal(defaultTestConcurrency(2, 1.5 * gib), 4);
});
