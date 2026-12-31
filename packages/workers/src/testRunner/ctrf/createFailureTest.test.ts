import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createFailureTest } from './createFailureTest.ts';

void test('a crash is reported with its exit code or signal and its stderr', () => {
  const stderr = ['Segmentation fault', '', 'at x'];
  assert.deepEqual(createFailureTest('/repo/a.test.js', { code: 3, stderr }), {
    name: 'a.test.js',
    status: 'failed',
    message: 'Exited with code 3\nSegmentation fault\nat x',
    trace: 'Segmentation fault\nat x',
  });
  const killed = { code: 1, signal: 'SIGSEGV', stderr };
  assert.match(
    createFailureTest('a.test.js', killed).message ?? '',
    /^Exited with code 1, signal SIGSEGV\nSegmentation fault/,
  );
  assert.equal(
    createFailureTest('a.test.js', { code: 3, stderr: [] }).message,
    'Exited with code 3',
  );
});
