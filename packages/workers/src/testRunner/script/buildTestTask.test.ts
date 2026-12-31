import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test, type TestContext } from 'node:test';
import { targetFromRequest } from '../../runtime/target.ts';
import { buildTestTask } from './buildTestTask.ts';

const packageDir = async (t: TestContext): Promise<string> => {
  const dir = await mkdtemp(path.join(tmpdir(), 'luchta-task-'));
  t.after(() => rm(dir, { force: true, recursive: true }));
  return dir;
};

test('reads the script the task command names', async (t) => {
  const cwd = await packageDir(t);
  const scripts = { test: 'jest', unit: 'node --test $DIR' };
  await writeFile(path.join(cwd, 'package.json'), JSON.stringify({ scripts }));
  const target = targetFromRequest({
    id: 'pkg#test',
    command: 'unit',
    cwd,
    env: { DIR: 'src' },
  });
  const task = await buildTestTask(target);
  assert.equal(task.target, target);
  assert.deepEqual(task.scripts, scripts);
  assert.equal(task.scriptName, 'unit');
  assert.deepEqual(task.commands, [
    { text: 'node --test $DIR', words: ['node', '--test', 'src'], assignments: {} },
  ]);
});

test('a package without scripts has no commands', async (t) => {
  const cwd = await packageDir(t);
  await writeFile(path.join(cwd, 'package.json'), '{}');
  const task = await buildTestTask({ cwd, taskArgs: ['test'], env: {} });
  assert.deepEqual(task.scripts, {});
  assert.deepEqual(task.commands, []);
});

test('rejects naming the package.json it cannot read', async (t) => {
  const cwd = await packageDir(t);
  const file = path.join(cwd, 'package.json');
  const task = () => buildTestTask({ cwd, taskArgs: ['test'], env: {} });
  const namesFile = (error: Error) => error.message.includes(file);
  await assert.rejects(task, namesFile);
  await writeFile(file, 'not json');
  await assert.rejects(task, namesFile);
});
