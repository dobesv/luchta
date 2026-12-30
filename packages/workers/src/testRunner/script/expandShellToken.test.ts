import assert from 'node:assert/strict';
import test from 'node:test';
import { expandShellToken } from './expandShellToken.ts';

void test('leaves a token without interpolation alone', () => {
  assert.deepEqual(expandShellToken('--selectProjects', {}), [
    '--selectProjects',
  ]);
});

void test('substitutes braced and bare references', () => {
  assert.deepEqual(expandShellToken('${OPTS}', { OPTS: '--onlyChanged' }), [
    '--onlyChanged',
  ]);
  assert.deepEqual(expandShellToken('$OPTS', { OPTS: '--onlyChanged' }), [
    '--onlyChanged',
  ]);
});

void test('uses the default when unset or empty', () => {
  assert.deepEqual(expandShellToken('${CONCURRENCY:-3}', {}), ['3']);
  assert.deepEqual(expandShellToken('${CONCURRENCY:-3}', { CONCURRENCY: '' }), [
    '3',
  ]);
  assert.deepEqual(
    expandShellToken('${CONCURRENCY:-3}', { CONCURRENCY: '6' }),
    ['6'],
  );
});

void test('splits a multi-word expansion into separate arguments', () => {
  assert.deepEqual(
    expandShellToken('${OPTS:-}', { OPTS: '--changedSince origin/main' }),
    ['--changedSince', 'origin/main'],
  );
});

void test('drops a token that expands to nothing', () => {
  assert.deepEqual(expandShellToken('${OPTS:-}', {}), []);
  assert.deepEqual(expandShellToken('${OPTS}', {}), []);
});

test('only variables of the environment itself have a value', () => {
  assert.deepEqual(expandShellToken('${constructor:-tests}', {}), ['tests']);
  assert.deepEqual(expandShellToken('$toString', {}), []);
});
