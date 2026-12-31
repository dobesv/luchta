import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { readFile, rm, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { test, type TestContext } from 'node:test';
import { promisify } from 'node:util';
import type { CtrfReport } from '../src/testRunner/ctrf/buildCtrf.ts';
import {
  createWorkspaceFromFiles,
  luchtaBin,
  type WorkspaceFiles,
} from './luchtaWorkspace.ts';

const entry = join(import.meta.dirname, 'testRunnerEntry.ts');

const quoted = (text: string): string => `'${text.replaceAll("'", `'\\''`)}'`;

const manifest = (name: string, script: string): string =>
  JSON.stringify({ name, version: '1.0.0', scripts: { test: script } });

const files = {
  'package.json': JSON.stringify({
    name: 'root',
    private: true,
    workspaces: ['packages/*'],
  }),
  // Marks the workspace root, which reported file names are relative to.
  'yarn.lock': '',
  'packages/pass/package.json': manifest('pass', 'node --test'),
  'packages/pass/src/sum.js': 'exports.sum = (a, b) => a + b;\n',
  'packages/pass/test/sum.test.js': `
const assert = require('node:assert/strict');
const { test } = require('node:test');
const { sum } = require('../src/sum.js');

test('adds two numbers', () => assert.equal(sum(1, 2), 3));
test('adds zero', () => assert.equal(sum(1, 0), 1));
`,
  'packages/fail/package.json': manifest('fail', 'node --test'),
  'packages/fail/test/broken.test.js': `
const assert = require('node:assert/strict');
const { test } = require('node:test');

test('expects the wrong answer', () => assert.equal(1 + 1, 3, 'bad sum'));
`,
  'packages/echo/package.json': manifest('echo', 'echo hi'),
};

/** A workspace whose `test` task runs on the test runner worker. */
const testWorkspace = async (
  t: TestContext,
  taskEnv: Record<string, { value: string }> = {},
  { task = {}, files: extraFiles = {} }: { task?: object; files?: WorkspaceFiles } = {},
) => {
  luchtaBin(); // Fail before creating anything when the binary is missing.
  const config = JSON.stringify({
    // Fixed so that subtasks have room whatever the host's CPU count.
    concurrency: { maxWeight: 4 },
    // `process.execPath` rather than `node`: a version manager's `node` shim
    // can't resolve a version under the workspace's temporary HOME.
    workers: {
      nodeTest: { command: `${quoted(process.execPath)} ${quoted(entry)}` },
    },
    tasks: {
      test: {
        worker: 'nodeTest',
        inputs: ['package.json', 'src/**', 'test/**'],
        outputs: ['coverage/node-test/**'],
        cache: {},
        env: taskEnv,
        ...task,
      },
    },
  });
  const workspace = await createWorkspaceFromFiles({
    files: {
      ...files,
      ...extraFiles,
      'luchta-config.sh': `#!/bin/sh\ncat <<'EOF'\n${config}\nEOF\n`,
    },
  });
  t.after(() => workspace.cleanup());
  const trace = join(workspace.dir, '../trace.jsonl');

  return {
    dir: workspace.dir,
    /** Runs the `test` task of `packages`, going on after a failure. */
    async run(packages: string[], env: Record<string, string> = {}) {
      const result = await workspace.luchta(
        [
          'run',
          'test',
          '--continue',
          // Memory pressure on the host would otherwise pause dispatch.
          '--no-mem-pressure',
          ...packages.flatMap(name => ['--package', name]),
        ],
        { LUCHTA_TEST_TRACE: trace, ...env },
      );
      return { code: result.code, output: result.stdout + result.stderr };
    },
    async report(name: string): Promise<CtrfReport> {
      const result = await workspace.luchta([
        'logs',
        'test',
        '--package',
        name,
        '--file',
        'report.ctrf.json',
      ]);
      assert.equal(result.code, 0, result.stdout + result.stderr);
      return JSON.parse(result.stdout) as CtrfReport;
    },
    /** The packages whose files ran, each with how it was scheduled. */
    async scheduled(): Promise<string[]> {
      const lines = (await readFile(trace, 'utf8')).trimEnd().split('\n');
      return lines
        .map(line => JSON.parse(line) as Record<string, string>)
        .filter(({ ev }) => ev === 'unit_finished')
        .map(event => `${event.package} ${event.mode}`)
        .sort();
    },
  };
};

const statuses = ({ results }: CtrfReport): string[] =>
  results.tests.map(({ name, status }) => `${status} ${name}`).sort();

const cases: { title: string; env: Record<string, string>; mode: string }[] = [
  { title: 'as subtasks', env: {}, mode: 'subtask' },
  {
    title: "in the worker's queue",
    env: { LUCHTA_NO_WORKER_SUBTASKS: '1' },
    mode: 'local',
  },
];

for (const { title, env, mode } of cases) {
  test(`files run ${title}, and each package gets its report`, async t => {
    const workspace = await testWorkspace(t);

    const run = await workspace.run(['pass', 'fail'], env);

    assert.notEqual(run.code, 0, run.output);
    assert.match(
      run.output,
      /packages\/fail\/test\/broken\.test\.js: child exited with code 1/,
    );
    assert.match(run.output, /bad sum/);
    assert.deepEqual(await workspace.scheduled(), [
      `fail ${mode}`,
      `pass ${mode}`,
    ]);
    const failed = await workspace.report('fail');
    assert.equal(failed.results.tool.name, 'luchta-test-runner');
    assert.deepEqual(statuses(failed), [
      'failed packages/fail/test/broken.test.js › expects the wrong answer',
    ]);
    assert.deepEqual(statuses(await workspace.report('pass')), [
      'passed packages/pass/test/sum.test.js › adds two numbers',
      'passed packages/pass/test/sum.test.js › adds zero',
    ]);
  });
}

test('coverage is written, and restored from the cache', async t => {
  const workspace = await testWorkspace(t, { COVERAGE: { value: '1' } });
  const directory = join(workspace.dir, 'packages/pass/coverage');
  const report = join(directory, 'node-test/coverage-final.json');
  // Only the shared cache keeps a task's outputs; without it, a missing output
  // makes the task run again.
  const sharedCache = {
    LUCHTA_SHARED_CACHE: 'local',
    LUCHTA_SHARED_CACHE_DIR: join(workspace.dir, '../shared-cache'),
    // By default a task this quick isn't stored.
    LUCHTA_SHARED_CACHE_MIN_DURATION_MS: '0',
  };

  const first = await workspace.run(['pass'], sharedCache);
  assert.equal(first.code, 0, first.output);
  const written = await readFile(report, 'utf8');
  const covered = Object.keys(JSON.parse(written) as object);
  assert.ok(
    covered.some(file => file.endsWith('packages/pass/src/sum.js')),
    written,
  );

  await rm(directory, { recursive: true });
  const second = await workspace.run(['pass'], sharedCache);
  assert.equal(second.code, 0, second.output);
  assert.equal(await readFile(report, 'utf8'), written);
  // One entry: the second run restored the file without running the tests.
  assert.deepEqual(await workspace.scheduled(), ['pass subtask']);
});

test('a script that no runner covers fails, naming the command', async t => {
  const workspace = await testWorkspace(t);

  const run = await workspace.run(['echo']);

  assert.notEqual(run.code, 0, run.output);
  assert.match(run.output, /No test runner covers "echo hi"/);
});

/** What the example's `test:node` task says about its cache key. */
const exampleCacheKey = async (cwd: string) => {
  const example = resolve(import.meta.dirname, '../../../examples/luchta-config.mts');
  // It asks git for files, so it needs a repository to run in.
  const { stdout } = await promisify(execFile)(process.execPath, [example], { cwd });
  const { tasks } = JSON.parse(stdout) as {
    tasks: Record<string, { inputs?: string[]; dependencies?: string[] }>;
  };
  const { inputs, dependencies } = tasks['test:node']!;
  return { inputs, dependencies };
};

test("with the example's cache key, a new runner or a test at the top of the package runs again", async t => {
  const manifestWith = (version: string) =>
    JSON.stringify({
      name: 'root',
      private: true,
      workspaces: ['packages/*'],
      dependencies: { '@dobesv/luchta-workers': version },
    });
  const lockWith = (version: string) => `__metadata:
  version: 8
  cacheKey: 10

"@dobesv/luchta-workers@npm:${version}":
  version: ${version}
  resolution: "@dobesv/luchta-workers@npm:${version}"
  languageName: node
  linkType: hard
`;
  const testFile = 'packages/top/a.test.js';
  const fileWith = (name: string) => `require('node:test').test('${name}', () => {});\n`;
  const { dir: repository } = await testWorkspace(t);
  const workspace = await testWorkspace(t, {}, {
    task: await exampleCacheKey(repository),
    files: {
      'package.json': manifestWith('1.0.0'),
      'yarn.lock': lockWith('1.0.0'),
      'packages/top/package.json': manifest('top', 'node --test'),
      [testFile]: fileWith('first'),
    },
  });
  const ran = async (): Promise<number> => {
    const { code, output } = await workspace.run(['top']);
    assert.equal(code, 0, output);
    return (await workspace.scheduled()).length;
  };
  assert.equal(await ran(), 1);
  assert.equal(await ran(), 1, 'nothing changed');

  await writeFile(join(workspace.dir, 'package.json'), manifestWith('1.0.1'));
  await writeFile(join(workspace.dir, 'yarn.lock'), lockWith('1.0.1'));
  assert.equal(await ran(), 2, 'the runner changed');
  assert.equal(await ran(), 2, 'nothing changed');

  await writeFile(join(workspace.dir, testFile), fileWith('second'));
  assert.equal(await ran(), 3, 'the test changed');
});
