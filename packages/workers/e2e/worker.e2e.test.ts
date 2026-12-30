import assert from 'node:assert/strict';
import { join } from 'node:path';
import { test, type TestContext } from 'node:test';
import { createWorkspace } from './luchtaWorkspace.ts';

const fixtureWorker = join(import.meta.dirname, 'fixtureWorker.ts');

// Luchta runs the worker command through `sh -c`.
const quoted = (text: string): string => `'${text.replaceAll("'", `'\\''`)}'`;

// `process.execPath` rather than `node`: a version manager's `node` shim can't
// resolve a version under the workspace's temporary HOME.
const workerCommand = `${quoted(process.execPath)} ${quoted(fixtureWorker)}`;

/** A workspace with one fixture-worker task, named after its command. */
const workspaceFor = async (t: TestContext, command: string) => {
  const workspace = await createWorkspace({
    tasks: { [command]: { worker: 'fx', command, cache: {} } },
    workerCommand,
  });
  t.after(() => workspace.cleanup());

  return {
    async run() {
      // Memory pressure on the host would otherwise pause dispatch.
      const result = await workspace.luchta([
        'run',
        command,
        '--no-mem-pressure',
      ]);
      return { ...result, output: result.stdout + result.stderr };
    },
    async logs(...args: string[]): Promise<string> {
      const result = await workspace.luchta(['logs', command, ...args]);
      assert.equal(result.code, 0, result.stdout + result.stderr);
      return result.stdout;
    },
  };
};

test('plain run succeeds and its output is in the logs', async t => {
  const task = await workspaceFor(t, 'plain');

  const run = await task.run();
  assert.equal(run.code, 0, run.output);
  assert.match(await task.logs(), /fixture plain ok/);
});

test('a failing run fails the build and shows its stderr', async t => {
  const task = await workspaceFor(t, 'fail');

  const run = await task.run();
  assert.notEqual(run.code, 0, run.output);
  assert.match(run.output, /fixture failure detail/);
});

test('a report is stored and retrievable', async t => {
  const task = await workspaceFor(t, 'report');

  const run = await task.run();
  assert.equal(run.code, 0, run.output);
  assert.equal(await task.logs('--file', 'note.txt'), 'fixture report body');
});

test('subtasks are granted and settled', async t => {
  const task = await workspaceFor(t, 'subtasks');

  const run = await task.run();
  assert.equal(run.code, 0, run.output);
  const logs = await task.logs();
  assert.match(logs, /granted one/);
  assert.match(logs, /granted two/);
});
