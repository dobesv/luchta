import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createJobContext } from './jobContext.ts';
import type { WorkerResponse } from './protocol.ts';

void test('stdout and stderr emit log responses tagged with the job id', () => {
  const out: WorkerResponse[] = [];
  const ctx = createJobContext(
    'pkg#task',
    r => out.push(r),
    new AbortController().signal,
  );
  ctx.stdout('hello');
  ctx.stderr('oops');
  assert.deepEqual(out, [
    { type: 'log', id: 'pkg#task', stream: 'stdout', line: 'hello' },
    { type: 'log', id: 'pkg#task', stream: 'stderr', line: 'oops' },
  ]);
});

void test('report emits a report response tagged with the job id', () => {
  const out: WorkerResponse[] = [];
  const ctx = createJobContext(
    'pkg#task',
    r => out.push(r),
    new AbortController().signal,
  );
  ctx.report('eslint.sarif', 'application/sarif+json', '{"version":"2.1.0"}');
  assert.deepEqual(out, [
    {
      type: 'report',
      id: 'pkg#task',
      filename: 'eslint.sarif',
      mimeType: 'application/sarif+json',
      content: '{"version":"2.1.0"}',
    },
  ]);
});

void test('progress emits only when negotiated by the engine', () => {
  const out: WorkerResponse[] = [];
  const write = (response: WorkerResponse): void => {
    out.push(response);
  };
  const signal = new AbortController().signal;
  const snapshot = { completed: 3, skipped: 1, running: 2, pending: 4 };

  createJobContext('legacy#task', write, signal).progress(snapshot);
  assert.deepEqual(out, []);

  createJobContext('pkg#task', write, signal, true).progress(snapshot);
  assert.deepEqual(out, [{ type: 'progress', id: 'pkg#task', ...snapshot }]);
});

void test('ctx.spawn captures child output as log responses and resolves the exit code', async () => {
  const out: WorkerResponse[] = [];
  const ctx = createJobContext(
    'job-1',
    r => out.push(r),
    new AbortController().signal,
  );
  const code = await ctx.spawn('node', [
    '-e',
    "process.stdout.write('a\\nb\\n'); process.stderr.write('e\\n'); process.exit(3)",
  ]);
  assert.equal(code, 3);
  assert.deepEqual(out, [
    { type: 'log', id: 'job-1', stream: 'stdout', line: 'a' },
    { type: 'log', id: 'job-1', stream: 'stdout', line: 'b' },
    { type: 'log', id: 'job-1', stream: 'stderr', line: 'e' },
  ]);
});
