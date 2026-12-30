import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import { relativizeOutputs } from './relativizeOutputs.ts';

void test('maps absolute paths under cwd to sorted, deduped, forward-slash relative paths', () => {
  const cwd = '/repo/pkg';
  const result = relativizeOutputs(cwd, [
    path.join(cwd, 'dist', 'js', 'b.js'),
    path.join(cwd, 'dist', 'js', 'a.js'),
    path.join(cwd, 'dist', 'js', 'a.js'),
  ]);
  assert.deepEqual(result, ['dist/js/a.js', 'dist/js/b.js']);
});

void test('leaves already-relative paths as-is (forward slashes)', () => {
  assert.deepEqual(relativizeOutputs('/repo/pkg', ['dist/js/a.js']), [
    'dist/js/a.js',
  ]);
});
