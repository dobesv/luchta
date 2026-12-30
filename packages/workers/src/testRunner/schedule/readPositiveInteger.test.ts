import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readPositiveInteger } from './readPositiveInteger.ts';

const name = 'SOME_LIMIT';

// Callers pass the result on as a Luchta weight, which must be a u32 above 0.
test('a fractional fallback is floored', () => {
  assert.equal(readPositiveInteger({}, name, 1.9), 1);
  assert.equal(readPositiveInteger({}, name, 7.75), 7);
});

test('a fallback below 1 becomes 1', () => {
  assert.equal(readPositiveInteger({}, name, 0.5), 1);
  assert.equal(readPositiveInteger({}, name, -3), 1);
});

test('a valid environment value wins over the fallback', () => {
  assert.equal(readPositiveInteger({ [name]: '12' }, name, 3), 12);
});

test('an invalid environment value falls back', () => {
  for (const value of ['', '0', '-2', '2.5', 'abc']) {
    assert.equal(
      readPositiveInteger({ [name]: value }, name, 3),
      3,
      `for ${JSON.stringify(value)}`,
    );
  }
});
