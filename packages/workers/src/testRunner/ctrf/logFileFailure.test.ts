import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import { logFileFailure } from './logFileFailure.ts';

void test('logFileFailure names files relative to the root', () => {
  const rootDir = path.join(path.sep, 'repo');
  const lines: string[] = [];
  const ctx = { stderr: (line: string) => lines.push(line) };
  for (const file of ['src/a.test.js', 'test/b.test.js']) {
    logFileFailure(path.join(rootDir, file), { code: 1, stderr: [] }, [], ctx, rootDir);
  }
  assert.deepEqual(lines, [
    'src/a.test.js: child exited with code 1',
    'test/b.test.js: child exited with code 1',
  ]);
});

void test('logFileFailure leaves out stderr, which was printed already', () => {
  const lines: string[] = [];
  const ctx = { stderr: (line: string) => lines.push(line) };
  const rootDir = path.join(path.sep, 'repo');
  const result = { code: 1, stderr: ['printed'] };
  logFileFailure(path.join(rootDir, 'a.test.js'), result, [], ctx, rootDir);
  assert.deepEqual(lines, ['a.test.js: child exited with code 1']);
});
