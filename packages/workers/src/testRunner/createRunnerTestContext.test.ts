import assert from 'node:assert/strict';
import { mkdtemp, realpath, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { createRunnerTestContext } from '../testing/index.ts';
import { nodeTestRunner } from './nodeTest/nodeTestRunner.ts';
import { testPackage } from './testing/workerHarness.ts';

const bounded = { timeout: 30_000 };
const env = { PATH: process.env.PATH ?? '' };

void test('a runner plans and runs a package as under the worker', bounded, async t => {
  const cwd = await realpath(
    await testPackage(t, 'node --test', {
      'a.test.js': "require('node:test').test('works', () => {});\n",
    }),
  );
  const { task, ctx, stdout, stderr } = await createRunnerTestContext({ cwd });
  const plan = await nodeTestRunner().plan(task, ctx);
  assert.equal(plan?.units.length, 1);
  const result = await plan.units[0]!.run(ctx);
  assert.equal(result.passed, true);
  assert.deepEqual(result.tests.map(({ name }) => name), ['works']);
  assert.deepEqual(stdout, []);
  assert.deepEqual(stderr, []);
});

void test('the task is the one the script and environment describe', async t => {
  const cwd = await testPackage(t, 'unused', {
    'package.json': JSON.stringify({
      name: '@scope/pkg',
      scripts: { 'test:unit': 'check $DIR' },
    }),
  });
  const { task, ctx } = await createRunnerTestContext({
    cwd: path.relative(process.cwd(), cwd),
    script: 'test:unit',
    env: { DIR: 'src' },
    concurrency: 3,
  });
  assert.equal(task.scriptName, 'test:unit');
  assert.deepEqual(task.commands[0]!.words, ['check', 'src']);
  assert.deepEqual(task.target, {
    cwd,
    packageName: '@scope/pkg',
    task: 'test:unit',
    taskArgs: ['test:unit'],
    env: { DIR: 'src' },
  });
  assert.equal(ctx.scheduler.concurrency, 3);
  assert.equal(ctx.scheduler.heldSubtaskWeight(), 0);
});

void test('defaults to the test script, no environment and concurrency 1', async t => {
  const cwd = await testPackage(t, 'check');
  const { task, ctx } = await createRunnerTestContext({ cwd });
  assert.equal(task.scriptName, 'test');
  assert.deepEqual(task.target.env, {});
  assert.equal(task.target.packageName, undefined);
  assert.equal(ctx.scheduler.concurrency, 1);
  assert.equal(ctx.signal.aborted, false);
});

void test('collects lines from the context and from children in order', bounded, async t => {
  const cwd = await testPackage(t, 'check');
  const { ctx, stdout, stderr } = await createRunnerTestContext({ cwd });
  ctx.stdout('before');
  const { code } = await ctx.runChild(
    process.execPath,
    ['--eval', "console.log('child'); console.log('taken'); console.error('problem');"],
    { cwd, env, onStdoutLine: line => line === 'taken' },
  );
  ctx.stdout('after');
  ctx.stderr('last');
  assert.equal(code, 0);
  assert.deepEqual(stdout, ['before', 'child', 'after']);
  assert.deepEqual(stderr, ['problem', 'last']);
});

void test('aborting the signal kills the children', bounded, async t => {
  const cwd = await testPackage(t, 'check');
  const controller = new AbortController();
  const { ctx } = await createRunnerTestContext({
    cwd,
    signal: controller.signal,
  });
  let ready!: () => void;
  const started = new Promise<void>(resolve => {
    ready = resolve;
  });
  const running = ctx.runChild(
    process.execPath,
    ['--eval', "console.log('up'); setInterval(() => {}, 1000);"],
    { cwd, env, onStdoutLine: ready },
  );
  await started;
  controller.abort();
  assert.equal(ctx.signal.aborted, true);
  assert.equal((await running).signal, 'SIGTERM');
});

void test('a directory without a package.json is named', async t => {
  const cwd = await mkdtemp(path.join(tmpdir(), 'luchta-runner-context-'));
  t.after(() => rm(cwd, { recursive: true, force: true }));
  await assert.rejects(createRunnerTestContext({ cwd }), (error: Error) =>
    error.message.includes(cwd),
  );
});
