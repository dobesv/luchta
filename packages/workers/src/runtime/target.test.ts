import assert from 'node:assert/strict';
import { test } from 'node:test';
import { splitArgs, targetFromRequest, targetFromResolve } from './target.ts';

void test('splitArgs splits a command string, honoring quotes', () => {
  assert.deepEqual(splitArgs('build --flag'), ['build', '--flag']);
  assert.deepEqual(splitArgs('-o "two words" -v'), ['-o', 'two words', '-v']);
  assert.deepEqual(splitArgs(''), []);
});

void test('targetFromRequest derives cwd, packageName, task, taskArgs', () => {
  const target = targetFromRequest({
    id: '@scope/app#build',
    command: 'build --env-name js',
    cwd: '/repo/packages/app',
    workspace: '@scope/app',
  });
  assert.equal(target.cwd, '/repo/packages/app');
  assert.equal(target.packageName, '@scope/app');
  assert.equal(target.task, 'build');
  assert.deepEqual(target.taskArgs, ['build', '--env-name', 'js']);
});

void test('targetFromRequest handles a root task id (#task)', () => {
  const target = targetFromRequest({
    id: '#lint',
    command: 'lint',
    cwd: '/repo',
  });
  assert.equal(target.task, 'lint');
  assert.equal(target.packageName, undefined);
});

void test('targetFromResolve uses package and name fields', () => {
  const target = targetFromResolve({
    id: '@scope/app#build',
    name: 'build',
    package: '@scope/app',
    cwd: '/repo/packages/app',
  });
  assert.equal(target.packageName, '@scope/app');
  assert.equal(target.task, 'build');
});

void test('targetFromRequest surfaces the request env', () => {
  const t = targetFromRequest({
    id: 'p#lint',
    command: 'lint',
    cwd: '/x',
    env: { ESLINT_OPTS: '--fix' },
  });
  assert.deepEqual(t.env, { ESLINT_OPTS: '--fix' });
});

void test('targetFromRequest defaults env to an empty object', () => {
  const t = targetFromRequest({ id: 'p#lint', command: 'lint' });
  assert.deepEqual(t.env, {});
});

void test('targetFromResolve yields an empty env', () => {
  const t = targetFromResolve({ id: 'p#lint', name: 'lint', package: 'p' });
  assert.deepEqual(t.env, {});
});

void test('targetFromResolve falls back to the task name when the command is blank', () => {
  // luchta sends `command: ""` for a task with no explicit command.
  for (const command of ['', '   ']) {
    const t = targetFromResolve({ id: 'p#lint', name: 'lint', command, package: 'p' });
    assert.deepEqual(t.taskArgs, ['lint']);
  }
  const explicit = targetFromResolve({
    id: 'p#lint',
    name: 'lint',
    command: 'eslint --fix',
    package: 'p',
  });
  assert.deepEqual(explicit.taskArgs, ['eslint', '--fix']);
});
