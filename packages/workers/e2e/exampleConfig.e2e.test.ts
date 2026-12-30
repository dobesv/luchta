import assert from 'node:assert/strict';
import { readFile, realpath } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { test, type TestContext } from 'node:test';
import { pathToFileURL } from 'node:url';
import {
  createWorkspaceFromFiles,
  luchtaBin,
  type Workspace,
} from './luchtaWorkspace.ts';

interface PrintedConfig {
  workers: Record<string, { command: string; dependsOn?: string[] }>;
  tasks: Record<
    string,
    {
      worker?: string;
      dependsOn?: string[];
      inputs?: string[];
      dependencies?: string[];
      outputs?: string[];
      weight?: number;
      env?: Record<string, { input?: boolean }>;
    }
  >;
}

const examplePath = resolve(
  import.meta.dirname,
  '../../../examples/luchta-config.mts',
);
const fixtureWorker = join(import.meta.dirname, 'fixtureWorker.ts');
const runtime = pathToFileURL(resolve(import.meta.dirname, '../src/index.ts'));

const quoted = (text: string): string => `'${text.replaceAll("'", `'\\''`)}'`;

/** Accepts every task, and records which it was asked about. */
const resolveStub = `
import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

for await (const line of createInterface({ input: process.stdin })) {
  const { type, id } = JSON.parse(line);
  if (type !== 'resolveTask') continue;
  appendFileSync('resolved.log', id + '\\n');
  const result = { decision: 'accept' };
  console.log(JSON.stringify({ type: 'resolved', id, result }));
}
`;

/** The example as the config of a small monorepo that fits its tasks. */
const exampleWorkspace = async (t: TestContext): Promise<Workspace> => {
  const workspace = await createWorkspaceFromFiles({
    files: {
      'luchta-config.mts': await readFile(examplePath, 'utf8'),
      'package.json': JSON.stringify({
        name: 'root',
        private: true,
        workspaces: ['packages/*'],
      }),
      'packages/a/package.json': JSON.stringify({
        name: 'a',
        version: '1.0.0',
        scripts: {
          'build:types': 'tsc',
          build: 'echo build',
          test: 'echo test',
          'test:node': 'node --test',
          lint: 'echo lint',
        },
        dependencies: { graphql: '^16.0.0' },
      }),
      'packages/a/tsconfig.json': '{ "include": ["src"] }\n',
      'packages/a/src/index.ts': 'export const a = 1;\n',
      // Gives the package the example's heavier `test` override.
      'packages/a/playwright.config.ts': 'export default {};\n',
      // No package.json beside it, so the example must skip it.
      'packages/a/e2e/playwright.config.ts': 'export default {};\n',
      'packages/a/src/user.graphql': 'query User { user { id } }\n',
      'tools/my-worker/main.mts': [
        `import { runWorkerMain } from ${JSON.stringify(runtime.href)};`,
        'runWorkerMain({ run: async () => 0 });',
        '',
      ].join('\n'),
      'tools/graphql-codegen/resolve.mts': resolveStub,
      // The Go worker isn't built for these tests.
      'stub-bin/luchta-tsc-worker': `#!/bin/sh\nexec node ${quoted(fixtureWorker)}\n`,
      // The example's shebang needs a `node` that works under the temporary
      // HOME, which a version manager's shim doesn't.
      'stub-bin/node': `#!/bin/sh\nexec ${quoted(process.execPath)} "$@"\n`,
    },
    pathDirs: [dirname(luchtaBin()), 'stub-bin'],
  });
  t.after(() => workspace.cleanup());
  return workspace;
};

test('the example prints a config with the expected shape', async t => {
  const workspace = await exampleWorkspace(t);

  const result = await workspace.exec(process.execPath, ['luchta-config.mts']);
  assert.equal(result.code, 0, result.stderr);
  const { workers, tasks } = JSON.parse(result.stdout) as PrintedConfig;

  assert.deepEqual(Object.keys(workers).sort(), [
    'bash',
    'graphql-codegen',
    'my-worker',
    'nodeTest',
    'tsc',
    'yarn',
  ]);
  const root = await realpath(workspace.dir);
  const pnpOptions = [
    `'--require' '${root}/.pnp.cjs'`,
    `'--experimental-loader' '${pathToFileURL(root).href}/.pnp.loader.mjs'`,
  ].join(' ');
  assert.deepEqual(workers['my-worker']?.command.split(' -- '), [
    'luchta-yarn-filter',
    'luchta-lazy-worker',
    "luchta-worker-watcher --watch '.pnp.*' --watch 'tools/my-worker/**/*.mts'",
    `node --expose-gc ${pnpOptions} '${root}/tools/my-worker/main.mts'`,
  ]);
  assert.deepEqual(workers['graphql-codegen']?.command.split(' -- '), [
    "luchta-yarn-filter --dependency 'graphql'",
    "luchta-file-exists-filter 'src/**/*.graphql'",
    `luchta-extra-resolve-worker env -u NODE_OPTIONS node '${root}/tools/graphql-codegen/resolve.mts'`,
    'luchta-lazy-worker',
    `node --expose-gc '--max-old-space-size=4096' ${pnpOptions} '${root}/tools/graphql-codegen/main.mts'`,
  ]);
  assert.deepEqual(workers.nodeTest?.command.split(' -- '), [
    'luchta-yarn-filter',
    'luchta-lazy-worker',
    "luchta-worker-watcher --watch '.pnp.*' --watch 'tools/test-runner.mjs'",
    `node --expose-gc ${pnpOptions} '${root}/tools/test-runner.mjs'`,
  ]);
  assert.deepEqual(workers.nodeTest?.dependsOn, ['#yarn-install']);
  assert.equal(tasks['test:node']?.worker, 'nodeTest');
  assert.ok(tasks['test:node']?.inputs?.includes('#tools/test-runner.mjs'));
  assert.deepEqual(tasks['test:node']?.dependencies, [
    '**/*',
    '#@dobesv/luchta-workers',
  ]);
  assert.deepEqual(tasks['test:node']?.outputs, ['coverage/node-test/**']);
  assert.equal(tasks['test:node']?.env?.COVERAGE?.input, true);
  assert.equal(tasks.test?.worker, 'yarn');
  assert.equal(tasks['a#test']?.worker, 'yarn');
  assert.equal(tasks['build:types']?.worker, 'tsc');
  assert.equal(tasks['a#test']?.weight, 4);
  assert.deepEqual(
    Object.keys(tasks).filter(name => name.endsWith('#test')),
    ['a#test'],
  );

  const yarnTasks = Object.entries(tasks).filter(
    ([name, task]) => task.worker === 'yarn' && name !== '#yarn-install',
  );
  assert.notEqual(yarnTasks.length, 0);
  for (const [name, task] of yarnTasks) {
    assert.ok(task.dependsOn?.includes('#yarn-install'), name);
  }
});

test('luchta check accepts the example', async t => {
  const workspace = await exampleWorkspace(t);

  const result = await workspace.luchta(['check']);
  assert.equal(result.code, 0, result.stdout + result.stderr);
  // Reached only if both filters in front of the resolver kept the task.
  const resolved = await readFile(join(workspace.dir, 'resolved.log'), 'utf8');
  assert.equal(resolved, 'a#codegen\n');
});
