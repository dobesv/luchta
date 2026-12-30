import assert from 'node:assert/strict';
import { test } from 'node:test';
import { spawnCaptured } from './spawnCaptured.ts';
import type { LogStream } from './protocol.ts';

void test('streams stdout and stderr lines and resolves the exit code', async () => {
  const events: Array<[LogStream, string]> = [];
  const code = await spawnCaptured(
    'node',
    [
      '-e',
      "process.stdout.write('one\\ntwo\\n'); process.stderr.write('err\\n')",
    ],
    (stream, line) => events.push([stream, line]),
  );
  assert.equal(code, 0);
  assert.deepEqual(events, [
    ['stdout', 'one'],
    ['stdout', 'two'],
    ['stderr', 'err'],
  ]);
});

void test('writes opts.input to the child stdin', async () => {
  const events: Array<[LogStream, string]> = [];
  const code = await spawnCaptured(
    'node',
    ['-e', 'process.stdin.pipe(process.stdout)'],
    (stream, line) => events.push([stream, line]),
    { input: 'piped-line\n' },
  );
  assert.equal(code, 0);
  assert.deepEqual(events, [['stdout', 'piped-line']]);
});

void test('rejects when the command cannot be spawned', async () => {
  await assert.rejects(
    spawnCaptured('this-command-does-not-exist-xyz', [], () => {}),
  );
});
