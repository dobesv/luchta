import assert from 'node:assert/strict';
import { test } from 'node:test';
import { errorDetail, shutDownError, TestTaskError, toError } from './errors.ts';

const unprintable = new Proxy(
  {},
  {
    get: () => {
      throw new Error('no reading');
    },
    getPrototypeOf: () => {
      throw new Error('no prototype');
    },
  },
);

test('an error is shown with its stack, a failure of the task without', () => {
  assert.match(errorDetail(new Error('boom')), /^Error: boom\n\s+at /);
  assert.equal(errorDetail(new TestTaskError('bad script')), 'bad script');
  assert.equal(shutDownError().stack, undefined);
});

test('any thrown value has a detail and an error', () => {
  for (const [thrown, text] of [
    ['boom', 'boom'],
    [undefined, 'undefined'],
    [null, 'null'],
    [5n, '5n'],
    [Symbol('s'), 'Symbol(s)'],
    [{ code: 7 }, '{ code: 7 }'],
    [Object.create(null), '[Object: null prototype] {}'],
  ] as const) {
    assert.equal(errorDetail(thrown), text);
    assert.equal(toError(thrown).message, text);
  }
  for (const thrown of [
    unprintable,
    Object.assign(new Error('x'), { message: {} }),
    Object.assign(new Error('x'), { stack: 5 }),
  ]) {
    assert.equal(typeof errorDetail(thrown), 'string');
    assert.equal(typeof toError(thrown).message, 'string');
  }
});
