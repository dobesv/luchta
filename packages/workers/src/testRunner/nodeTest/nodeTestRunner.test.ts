import assert from 'node:assert/strict';
import { realpathSync } from 'node:fs';
import path from 'node:path';
import test, { type TestContext } from 'node:test';
import { pathToFileURL } from 'node:url';
import type { Target } from '../../runtime/target.ts';
import { buildTestTask } from '../script/buildTestTask.ts';
import {
  fakeContext,
  testPackage,
  waitUntil,
} from '../testing/workerHarness.ts';
import type {
  CtrfTest,
  FileResult,
  PackagePlan,
  ScriptCommand,
  TestTask,
} from '../types.ts';
import { nodeTestRunner, type NodeTestRunnerOptions } from './nodeTestRunner.ts';

const bounded = { timeout: 30_000 };

const passing = "require('node:test').test('works', () => {});\n";

/** A test that prints each of `expressions` as JSON, one per line. */
const printing = (...expressions: string[]): string =>
  `require('node:test').test('prints', () => {
    for (const value of [${expressions.join(', ')}]) {
      console.log(JSON.stringify(value) ?? 'undefined');
    }
  });\n`;

interface Setup {
  script?: string;
  files: Record<string, string>;
  options?: NodeTestRunnerOptions;
  env?: Record<string, string>;
}

const setUp = async (
  t: TestContext,
  { script = 'node --test', files, options, env = {} }: Setup,
) => {
  // The paths a child reports are real ones, and a temp directory can be a link.
  const cwd = realpathSync(await testPackage(t, script, files));
  const target: Target = { cwd, taskArgs: ['test'], env };
  const task: TestTask = await buildTestTask(target);
  const context = fakeContext();
  const plan = () => nodeTestRunner(options).plan(task, context.ctx);
  return { ...context, cwd, task, plan };
};

const unitFiles = (plan: PackagePlan | undefined, cwd: string): string[] =>
  (plan?.units ?? []).map(({ file }) =>
    path.relative(cwd, file).replaceAll(path.sep, '/'),
  );

/** Plans the package and runs its units one after the other. */
const run = async (t: TestContext, setup: Setup) => {
  const prepared = await setUp(t, setup);
  const plan = await prepared.plan();
  const results: FileResult[] = [];
  for (const unit of plan?.units ?? []) {
    results.push(await unit.run(prepared.ctx));
  }
  return { ...prepared, results, tests: results.flatMap(({ tests }) => tests) };
};

void test('reports passing, failing and skipped tests', bounded, async t => {
  const { results, tests, cwd, stderr } = await run(t, {
    files: {
      'a.test.js': `const { test } = require('node:test');
        test('works', () => {});
        test('breaks', () => { throw new Error('expected failure'); });
        test('waits', { skip: true }, () => {});`,
    },
  });
  assert.deepEqual(
    tests.map(({ name, status }) => [name, status]),
    [
      ['works', 'passed'],
      ['breaks', 'failed'],
      ['waits', 'skipped'],
    ],
  );
  assert.equal(results[0]!.file, path.join(cwd, 'a.test.js'));
  assert.equal(results[0]!.passed, false);
  assert.ok(results[0]!.durationMs > 0);
  assert.equal(tests[1]!.message, 'expected failure');
  assert.match(tests[1]!.trace ?? '', /a\.test\.js:3/);
  assert.ok(!tests[1]!.trace?.includes(cwd), 'paths are relative to the root');
  assert.match(stderr.join('\n'), /a\.test\.js: child exited with code 1/);
  assert.match(stderr.join('\n'), /expected failure/);
});

const statuses = (tests: readonly CtrfTest[]) =>
  Object.fromEntries(tests.map(({ name, status }) => [name, status]));

void test('a failing todo test does not fail its file', bounded, async t => {
  const { results, tests } = await run(t, {
    files: {
      'a.test.js': `require('node:test').test('later', { todo: true }, () => {
        throw new Error('not yet');
      });`,
    },
  });
  assert.equal(results[0]!.passed, true);
  assert.deepEqual(statuses(tests), { later: 'skipped' });
});

void test('a real failure beside a failing todo test still counts', bounded, async t => {
  const { results, tests } = await run(t, {
    files: {
      'a.test.js': `const { test } = require('node:test');
        const fail = () => { throw new Error('expected failure'); };
        test('later', { todo: true }, fail);
        test('real', fail);`,
    },
  });
  assert.equal(results[0]!.passed, false);
  assert.deepEqual(statuses(tests), { later: 'skipped', real: 'failed' });
});

// Node counts none of these as passed, whether or not they ran.
void test('todo and skipped tests are skipped', bounded, async t => {
  const { results, tests } = await run(t, {
    files: {
      'a.test.js': `const { test } = require('node:test');
        test('todo that passes', { todo: true }, () => {});
        test('todo with an empty reason', { todo: '' }, () => {});
        test.todo('todo without a body');
        test('skip', { skip: true }, () => {});
        test('skip with a reason', { skip: 'why' }, () => {});
        test('skip with an empty reason', { skip: '' }, () => {});
        test('skip while running', t => t.skip());
        test('neither', { skip: false, todo: false }, () => {});`,
    },
  });
  assert.equal(results[0]!.passed, true);
  assert.deepEqual(statuses(tests), {
    'todo that passes': 'skipped',
    'todo with an empty reason': 'skipped',
    'todo without a body': 'skipped',
    skip: 'skipped',
    'skip with a reason': 'skipped',
    'skip with an empty reason': 'skipped',
    'skip while running': 'skipped',
    neither: 'passed',
  });
});

void test('names the suites each test ran in', bounded, async t => {
  const { tests } = await run(t, {
    files: {
      'a.test.js': `const { describe, test } = require('node:test');
        describe('outer', () => {
          describe('text', () => { test('same leaf', () => {}); });
          describe('image', () => {
            test('same leaf', () => { throw new Error('expected failure'); });
          });
        });
        test('last', () => {});`,
    },
  });
  assert.deepEqual(
    tests
      .filter(({ name }) => /same leaf$|last$/.test(name))
      .map(({ name, status }) => [name, status]),
    [
      ['outer > text > same leaf', 'passed'],
      ['outer > image > same leaf', 'failed'],
      ['last', 'passed'],
    ],
  );
});

void test('output that looks like a result is only output', bounded, async t => {
  const line = '{"name":"fake","status":"passed"}';
  const { tests, stdout } = await run(t, {
    files: {
      'a.test.js': `require('node:test').test('real', () => {
        console.log('${line}');
      });`,
    },
  });
  assert.deepEqual(tests.map(({ name }) => name), ['real']);
  assert.deepEqual(stdout, [line]);
});

void test('a result survives output that ends without a newline', bounded, async t => {
  const { results, tests, stdout } = await run(t, {
    files: {
      'a.test.js': `require('node:test').test('prints', () => {
        process.stdout.write('no newline');
      });`,
    },
  });
  assert.equal(results[0]!.passed, true);
  assert.deepEqual(tests.map(({ name }) => name), ['prints']);
  assert.deepEqual(stdout, ['no newline']);
});

void test('a failure with a very long message keeps its name', bounded, async t => {
  // Each character of the second message takes six bytes once escaped.
  const { tests } = await run(t, {
    files: {
      'a.test.js': `const { test } = require('node:test');
        test('long', () => { throw new Error('x'.repeat(200_000)); });
        test('escaped', () => { throw new Error('\\u0001'.repeat(200_000)); });`,
    },
  });
  assert.deepEqual(
    tests.map(({ name, status }) => [name, status]),
    [
      ['long', 'failed'],
      ['escaped', 'failed'],
    ],
  );
  assert.equal(tests[0]!.message, 'x'.repeat(8192));
  assert.match(tests[1]!.message ?? '', /^\u0001{1000,8192}$/);
});

void test('a file that exits early fails once', bounded, async t => {
  const { results, tests } = await run(t, {
    files: { 'a.test.js': 'process.exit(3);' },
  });
  assert.equal(results[0]!.passed, false);
  assert.deepEqual(
    tests.map(({ name, status }) => [name, status]),
    [['a.test.js', 'failed']],
  );
});

void test('a file that cannot load reports why', bounded, async t => {
  const { results, tests, stderr } = await run(t, {
    files: { 'a.test.mjs': "import 'definitely-missing';" },
  });
  assert.equal(results[0]!.passed, false);
  assert.match(tests[0]?.message ?? '', /ERR_MODULE_NOT_FOUND/);
  assert.match(stderr.join('\n'), /ERR_MODULE_NOT_FOUND/);
});

void test('a file with no tests passes as one', bounded, async t => {
  const { results, tests } = await run(t, { files: { 'a.test.js': '' } });
  assert.equal(results[0]!.passed, true);
  assert.deepEqual(
    tests.map(({ name, status }) => [name, status]),
    [['a.test.js', 'passed']],
  );
});

void test('a file that never finishes is killed at its deadline', bounded, async t => {
  const hanging = 'setInterval(() => {}, 1000);';
  const { results, tests } = await run(t, {
    files: { 'a.test.js': hanging },
    options: { fileTimeoutMs: 500 },
  });
  assert.equal(results[0]!.passed, false);
  assert.equal(tests.at(-1)!.message, 'Timed out after 500ms');

  const own = await run(t, {
    files: { 'a.test.js': hanging },
    options: { fileOptions: () => ({ timeoutMs: 400 }) },
  });
  assert.equal(own.tests.at(-1)!.message, 'Timed out after 400ms');
});

void test('a deadline is reported beside an earlier failure', bounded, async t => {
  const { results, tests } = await run(t, {
    files: {
      'a.test.js': `require('node:test').test('breaks', () => {
        throw new Error('expected failure');
      });
      setInterval(() => {}, 1000);`,
    },
    options: { fileTimeoutMs: 2000 },
  });
  assert.equal(results[0]!.passed, false);
  assert.deepEqual(
    tests.map(({ name, message }) => [name, message]),
    [
      ['breaks', 'expected failure'],
      ['a.test.js', 'Timed out after 2000ms'],
    ],
  );
});

const stderrCases: Record<string, { body: string; passed: boolean }> = {
  'a passing test': {
    body: "test('t', () => { console.error('MARK'); });",
    passed: true,
  },
  'a test that fails with a message': {
    body: "test('t', () => { console.error('MARK'); throw new Error('boom'); });",
    passed: false,
  },
  'a test that fails without one': {
    body: `test('t', async () => {
      console.error('MARK');
      await new Promise(resolve => setTimeout(resolve, 100));
      throw { message: 1 };
    });`,
    passed: false,
  },
  'a file that exits early': {
    body: "console.error('MARK'); process.exitCode = 3;",
    passed: false,
  },
};

for (const [name, { body, passed }] of Object.entries(stderrCases)) {
  void test(`stderr is printed once: ${name}`, bounded, async t => {
    const { results, stdout, stderr } = await run(t, {
      files: { 'a.test.js': `const { test } = require('node:test');\n${body}` },
    });
    assert.equal(results[0]!.passed, passed);
    const output = [...stdout, ...stderr].join('\n');
    assert.equal(output.split('MARK').length - 1, 1, output);
    assert.match(stderr.join('\n'), /MARK/);
  });
}

void test('stderr is printed while the file still runs', bounded, async t => {
  const { ctx, plan, abort, stderr } = await setUp(t, {
    files: { 'a.test.js': "console.error('up'); setInterval(() => {}, 1000);" },
    options: { fileTimeoutMs: 10_000 },
  });
  let ended = false;
  const running = (await plan())!.units[0]!.run(ctx).finally(() => {
    ended = true;
  });
  await waitUntil(() => ended || stderr.length > 0);
  assert.deepEqual(stderr, ['up']);
  abort();
  await running;
});

void test("a failure without a message quotes its own stderr only", bounded, async t => {
  // The pauses let each test's stderr arrive before its result.
  const { tests } = await run(t, {
    files: {
      'a.test.js': `const { test } = require('node:test');
        const pause = () => new Promise(resolve => setTimeout(resolve, 100));
        test('first', async () => { console.error('EARLIER'); await pause(); });
        test('second', async () => {
          await pause();
          console.error('OWN');
          await pause();
          throw { message: 1 };
        });`,
    },
  });
  assert.equal(tests[1]!.status, 'failed');
  assert.equal(tests[1]!.message, 'OWN\n');
});

void test('aborting the job ends a running file', bounded, async t => {
  const { ctx, plan, abort, stdout } = await setUp(t, {
    files: { 'a.test.js': "console.log('up'); setInterval(() => {}, 1000);" },
  });
  const [unit] = (await plan())!.units;
  const running = unit!.run(ctx);
  await waitUntil(() => stdout.length > 0);
  abort();
  const result = await running;
  assert.equal(result.passed, false);
  assert.equal(result.tests[0]?.status, 'failed');
});

void test('aborting the job ends the wait for file options', bounded, async t => {
  const { ctx, plan, abort, stderr } = await setUp(t, {
    files: { 'a.test.js': passing },
    options: { fileOptions: () => new Promise(() => {}) },
  });
  const [unit] = (await plan())!.units;
  const running = unit!.run(ctx);
  abort();
  const result = await running;
  assert.equal(result.passed, false);
  const message = 'The worker shut down before the file ran';
  assert.equal(result.tests[0]?.message, message);
  assert.deepEqual(stderr, [`a.test.js: ${message}`]);
});

void test('file options that throw fail the file', bounded, async t => {
  const { results, tests, stderr } = await run(t, {
    files: { 'a.test.js': passing },
    options: {
      fileOptions: () => {
        throw new Error('no database');
      },
    },
  });
  assert.equal(results[0]!.passed, false);
  assert.deepEqual(tests.map(({ message }) => message), ['no database']);
  assert.match(stderr.join('\n'), /a\.test\.js: Error: no database/);
});

void test('a child gets the environment it is given', bounded, async t => {
  process.env.LUCHTA_AMBIENT_TEST = 'ambient';
  t.after(() => delete process.env.LUCHTA_AMBIENT_TEST);
  const names = ['LUCHTA_AMBIENT_TEST', 'TASK', 'FOO', 'BAR'];
  const setup: Setup = {
    script: 'FOO=1 BAR=1 node --test',
    env: { TASK: 'task', FOO: 'task' },
    files: {
      'a.test.js': printing(...names.map(name => `process.env.${name}`)),
    },
  };
  const fileOptions = () => ({ env: { BAR: '2' } });

  const own = await run(t, { ...setup, options: { fileOptions } });
  assert.deepEqual(own.stdout, ['undefined', '"task"', '"1"', '"2"']);

  const inherited = await run(t, {
    ...setup,
    options: { fileOptions, childEnv: 'worker' },
  });
  assert.deepEqual(inherited.stdout, ['"ambient"', '"task"', '"1"', '"2"']);
});

const nodeOptionsFile = { 'a.test.js': printing('process.env.NODE_OPTIONS') };

void test('a child gets no NODE_OPTIONS of the runner without PnP', bounded, async t => {
  const none = await run(t, { files: nodeOptionsFile });
  assert.deepEqual(none.stdout, ['undefined']);
  const own = await run(t, {
    files: nodeOptionsFile,
    env: { NODE_OPTIONS: '--no-deprecation' },
  });
  assert.deepEqual(own.stdout, ['"--no-deprecation"']);
});

void test('NODE_OPTIONS gains the flags of a PnP workspace', bounded, async t => {
  const { results, stdout, cwd } = await run(t, {
    files: {
      ...nodeOptionsFile,
      'yarn.lock': '',
      '.pnp.cjs': '',
      '.pnp.loader.mjs': '',
    },
    env: { NODE_OPTIONS: '--no-warnings' },
  });
  assert.equal(results[0]!.passed, true);
  const loader = pathToFileURL(path.join(cwd, '.pnp.loader.mjs')).href;
  assert.deepEqual(stdout.map(line => JSON.parse(line)), [
    `--no-warnings --require ${path.join(cwd, '.pnp.cjs')} --experimental-loader ${loader}`,
  ]);
});

void test('the PnP hook loads without an ESM loader', bounded, async t => {
  const { results, stdout } = await run(t, {
    files: {
      'yarn.lock': '',
      '.pnp.cjs': 'globalThis.hooked = true;',
      'a.test.js': `
        const assert = require('node:assert/strict');
        require('node:test').test('hooked', () => {
          assert.equal(globalThis.hooked, true);
          console.log('checked');
        });
      `,
    },
  });
  assert.equal(results[0]!.passed, true, results[0]!.tests[0]?.message);
  assert.deepEqual(stdout, ['checked']);
});

void test('the PnP hook is found under a path with spaces', bounded, async t => {
  const cwd = realpathSync(
    await testPackage(t, 'node --test', {
      'a b/package.json': '{"scripts":{"test":"node --test"}}',
      'a b/yarn.lock': '',
      'a b/.pnp.cjs': 'globalThis.hooked = true;',
      'a b/.pnp.loader.mjs': '',
      'a b/a.test.js': printing('globalThis.hooked'),
    }),
  );
  const { ctx, stdout } = fakeContext();
  const task = await buildTestTask({
    cwd: path.join(cwd, 'a b'),
    taskArgs: ['test'],
    env: { NODE_OPTIONS: '--no-warnings' },
  });
  const plan = await nodeTestRunner().plan(task, ctx);
  const result = await plan!.units[0]!.run(ctx);
  assert.equal(result.passed, true, result.tests[0]?.message);
  assert.deepEqual(stdout, ['true']);
});

void test("the command's Node options reach the child", bounded, async t => {
  const { stdout } = await run(t, {
    script: 'node --require ./setup.js --test-timeout 5000 --test',
    files: {
      'setup.js': 'globalThis.ready = true;',
      'a.test.js': printing(
        'globalThis.ready',
        // Node before 24 keeps the option and its value as two arguments.
        "/--test-timeout[= ]5000/.test(process.execArgv.join(' '))",
        "process.execArgv.some(arg => /force-exit|transform-types/.test(arg))",
      ),
    },
  });
  assert.deepEqual(stdout, ['true', 'true', 'false']);
});

const conditionalPackage = {
  'node_modules/dep/package.json': JSON.stringify({
    exports: { custom: './custom.js', extra: './extra.js', default: './main.js' },
  }),
  'node_modules/dep/custom.js': "module.exports = 'custom';",
  'node_modules/dep/extra.js': "module.exports = 'extra';",
  'node_modules/dep/main.js': "module.exports = 'main';",
  'a.test.js': printing("require('dep')"),
};

void test("a file's own Node options reach the child", bounded, async t => {
  const { stdout } = await run(t, {
    files: conditionalPackage,
    options: { fileOptions: () => ({ nodeArgs: ['--conditions=custom'] }) },
  });
  assert.deepEqual(stdout, ['"custom"']);
});

void test("`nodeArgs` replaces the command's Node options", bounded, async t => {
  const setup = {
    script: 'node --conditions=custom --test',
    files: conditionalPackage,
  };
  const list = await run(t, {
    ...setup,
    options: { nodeArgs: ['--conditions=extra'] },
  });
  assert.deepEqual(list.stdout, ['"extra"']);
  const computed = await run(t, {
    ...setup,
    options: { nodeArgs: () => [] },
  });
  assert.deepEqual(computed.stdout, ['"main"']);
});

void test('runs exactly the file whose name holds glob characters', bounded, async t => {
  const names = [
    '[id].test.js',
    '{a,b}.test.js',
    // What `?` for the brace would match as well.
    'xa,b}.test.js',
    '|a,b}.test.js',
    'i.test.js',
    '(g)/[...x].test.js',
    'x{1..3}/{a}.test.js',
  ];
  const { results, stdout } = await run(t, {
    files: Object.fromEntries(
      names.map(name => [name, printing(JSON.stringify(name))]),
    ),
  });
  assert.equal(results.length, names.length);
  assert.ok(results.every(({ passed }) => passed));
  assert.deepEqual(stdout.map(line => JSON.parse(line)).sort(), names.sort());
});

void test('units carry the default or the classified weights', async t => {
  const files = { 'a.test.js': '', 'b.test.js': '' };
  const summary = async (options?: NodeTestRunnerOptions) => {
    const { plan } = await setUp(t, { files, options });
    return (await plan())!.units.map(({ kind, weight, subtaskWeight }) => ({
      kind,
      weight,
      subtaskWeight,
    }));
  };
  const plain = { kind: 'node-test', weight: 1, subtaskWeight: undefined };
  assert.deepEqual(await summary(), [plain, plain]);
  const classified = { kind: 'database', weight: 3, subtaskWeight: 2 };
  assert.deepEqual(
    await summary({
      weight: 5,
      classify: file => (file.endsWith('b.test.js') ? classified : undefined),
    }),
    [{ ...plain, weight: 5 }, classified],
  );
});

void test('classify and fileOptions hear of the command and the kind', bounded, async t => {
  type Heard = [file: string, command: ScriptCommand, kind?: string];
  const classified: Heard[] = [];
  const asked: Heard[] = [];
  const { results, task } = await run(t, {
    script: 'A=1 node --test a.test.js && B=1 node --test b.test.js',
    files: { 'a.test.js': passing, 'b.test.js': passing },
    options: {
      name: 'mine',
      classify: (file, _task, command) => {
        classified.push([path.basename(file), command]);
        return command.assignments.B ? { kind: 'special' } : undefined;
      },
      fileOptions: (file, _task, { kind, command }) => {
        asked.push([path.basename(file), command, kind]);
        return undefined;
      },
    },
  });
  assert.ok(results.length === 2 && results.every(({ passed }) => passed));
  const [first, second] = task.commands;
  assert.deepEqual(classified, [
    ['a.test.js', first],
    ['b.test.js', second],
  ]);
  assert.deepEqual(asked, [
    ['a.test.js', first, 'mine'],
    ['b.test.js', second, 'special'],
  ]);
  for (const [index, command] of task.commands.entries()) {
    assert.equal(classified[index]![1], command);
    assert.equal(asked[index]![1], command);
  }
});

void test('callbacks that take only the file and the task still work', bounded, async t => {
  const classify = (file: string, task: TestTask) => ({
    kind: `${task.scriptName} ${path.basename(file)}`,
  });
  const fileOptions = (file: string, task: TestTask) => ({
    env: { SEEN: `${task.scriptName} ${path.basename(file)}` },
  });
  const { results, stdout, plan } = await run(t, {
    files: { 'a.test.js': printing('process.env.SEEN') },
    options: { classify, fileOptions },
  });
  assert.equal(results[0]!.passed, true);
  assert.deepEqual(stdout, ['"test a.test.js"']);
  assert.equal((await plan())!.units[0]!.kind, 'test a.test.js');
});

void test('every covered command adds its files, and no other is claimed', async t => {
  const { plan, task, cwd } = await setUp(t, {
    script: "node --test 'a/*.js' && tsc && node --test 'b/*.js' 'a/one.js'",
    files: { 'a/one.js': '', 'b/two.js': '' },
  });
  const planned = await plan();
  assert.deepEqual(unitFiles(planned, cwd), ['a/one.js', 'a/one.js', 'b/two.js']);
  const [first, , third] = task.commands;
  assert.equal(planned!.commands.length, 2);
  // By identity, which is how the worker tells what is left over.
  assert.equal(planned!.commands[0], first);
  assert.equal(planned!.commands[1], third);
});

void test('runs `yarn node --test` with its own Node, not through Yarn', bounded, async t => {
  const setup: Setup = {
    script: 'yarn node --conditions=custom --test a.test.js',
    // No PATH, so nothing could find `yarn`.
    env: {},
    files: { 'a.test.js': printing('process.execPath', 'process.execArgv') },
  };
  const { results, stdout, task, plan } = await run(t, setup);
  assert.equal(results[0]!.passed, true);
  assert.equal(stdout[0], JSON.stringify(process.execPath));
  assert.match(stdout[1] ?? '', /--conditions=custom/);
  assert.equal((await plan())!.commands[0], task.commands[0]);

  const declined = await setUp(t, { ...setup, options: { covers: () => false } });
  assert.equal(await declined.plan(), undefined);
});

void test('has no plan when it covers no command', async t => {
  const files = { 'a.test.js': '' };
  const none = await setUp(t, { files, options: { covers: () => false } });
  assert.equal(await none.plan(), undefined);
  const other = await setUp(t, { script: 'node a.test.js && tsc --test', files });
  assert.equal(await other.plan(), undefined);
  const argument = await setUp(t, { script: 'node build.js --test', files });
  assert.equal(await argument.plan(), undefined);
});

void test("covers a command with `--test` among Node's own options", async t => {
  for (const script of [
    'node --import ./x.js --test',
    'node --test src/a.test.js',
  ]) {
    const { plan, task } = await setUp(t, {
      script,
      files: { 'src/a.test.js': '' },
    });
    assert.deepEqual((await plan())?.commands, task.commands, script);
  }
});

void test("without patterns it finds Node's default files", async t => {
  const { plan, cwd } = await setUp(t, {
    files: {
      'test/a.test.js': '',
      'src/index.js': '',
      'node_modules/dep/a.test.js': '',
    },
  });
  assert.deepEqual(unitFiles(await plan(), cwd), ['test/a.test.js']);
});

void test('looks for TypeScript only when its child can run it', async t => {
  const planFor = async (script: string) => {
    const { plan, cwd } = await setUp(t, {
      script,
      files: { 'a.test.js': '', 'b.test.ts': '' },
    });
    return unitFiles(await plan(), cwd);
  };
  const both = ['a.test.js', 'b.test.ts'];
  assert.deepEqual(await planFor('node --experimental-strip-types --test'), both);
  assert.deepEqual(await planFor('node --no-strip-types --test'), ['a.test.js']);
  // Only transforming is off, which is the default.
  const transform = '--no-experimental-transform-types';
  assert.deepEqual(await planFor(`node --experimental-strip-types ${transform} --test`), both);
  assert.deepEqual(
    await planFor(`node ${transform} --test`),
    process.features.typescript ? both : ['a.test.js'],
  );
});

void test("looks for TypeScript as the child's NODE_OPTIONS say", async t => {
  const planFor = async (script: string, NODE_OPTIONS = '') => {
    const { plan, cwd } = await setUp(t, {
      script,
      env: { NODE_OPTIONS },
      files: { 'a.test.js': '', 'b.test.ts': '' },
    });
    return unitFiles(await plan(), cwd);
  };
  const both = ['a.test.js', 'b.test.ts'];
  const off = '--no-experimental-strip-types';
  const on = '--experimental-strip-types';
  assert.deepEqual(await planFor('node --test', `--no-warnings ${off}`), ['a.test.js']);
  assert.deepEqual(await planFor('node --test', on), both);
  assert.deepEqual(await planFor(`NODE_OPTIONS=${off} node --test`, on), ['a.test.js']);
  assert.deepEqual(await planFor(`node ${on} --test`, off), both);
  assert.deepEqual(await planFor(`node ${off} --test`, on), ['a.test.js']);
});

void test('`files` and `exclude` choose the files', async t => {
  const files = {
    'x/one.js': '',
    'x/two.js': '',
    'dist/a.test.js': '',
    'node_modules/dep/a.test.js': '',
    'a.test.js': '',
  };
  const listed = await setUp(t, {
    files,
    options: { files: async () => ['x/two.js', 'x/one.js', 'x/two.js'] },
  });
  assert.deepEqual(unitFiles(await listed.plan(), listed.cwd), ['x/one.js', 'x/two.js']);
  const excluding = await setUp(t, { files, options: { exclude: ['dist/**'] } });
  assert.deepEqual(unitFiles(await excluding.plan(), excluding.cwd), ['a.test.js']);
});

void test('refuses a coverage threshold', async t => {
  const flags = ['lines', 'branches', 'functions'].map(
    kind => `--test-coverage-${kind}`,
  );
  for (const flag of flags) {
    const { plan } = await setUp(t, {
      script: `node --test --experimental-test-coverage ${flag}=80`,
      files: { 'a.test.js': '' },
    });
    await assert.rejects(
      async () => plan(),
      new RegExp(`thresholds are not supported: ${flag}=80`),
    );
  }
});

for (const script of [
  "node --test $(git ls-files '*.test.js')",
  "node --test `git ls-files '*.test.js'`",
  'node --test > out.txt',
  'node --test *.js > out.txt',
]) {
  void test(`does not claim \`${script}\``, async t => {
    const { plan } = await setUp(t, { script, files: { 'a.test.js': passing } });
    assert.equal(await plan(), undefined);
  });
}

void test('a custom `covers` needs `files` and `nodeArgs` for syntax the reader does not know', async t => {
  const script = 'node --test $(git ls-files)';
  const files = { 'a.test.js': passing };
  const covers = () => true;
  const refused = await setUp(t, { script, files, options: { covers } });
  await assert.rejects(async () => refused.plan(), (error: Error) => {
    assert.ok(error.message.includes(script), error.message);
    assert.ok(error.message.includes('$(...)'), error.message);
    return true;
  });
  const list = () => ['a.test.js'];
  const { cwd, plan } = await setUp(t, {
    script,
    files,
    options: { covers, files: list, nodeArgs: [] },
  });
  assert.deepEqual(unitFiles(await plan(), cwd), ['a.test.js']);
  // Its Node options can't be told apart from the rest either.
  const optionless = await setUp(t, {
    script: 'node --conditions=$(cat which) --test',
    files,
    options: { covers, files: list },
  });
  await assert.rejects(async () => optionless.plan(), /Node options of .*`nodeArgs`/);
});

void test('`covers` gets the answer of the default check', async t => {
  const answers: [string, boolean][] = [];
  const { cwd, plan } = await setUp(t, {
    script: 'node build.js && node --test a.test.js && node --test > out.txt',
    files: { 'a.test.js': passing },
    options: {
      covers: ({ text }, _task, isNodeTest) => {
        answers.push([text, isNodeTest]);
        return isNodeTest;
      },
    },
  });
  assert.deepEqual(unitFiles(await plan(), cwd), ['a.test.js']);
  assert.deepEqual(answers, [
    ['node build.js', false],
    ['node --test a.test.js', true],
    ['node --test > out.txt', false],
  ]);
});

void test('a skipped suite is reported as skipped', bounded, async t => {
  const { results, tests } = await run(t, {
    files: {
      'alone.test.js': "require('node:test').describe.skip('off', () => {});",
      'beside.test.js': `const { describe, test } = require('node:test');
        describe.skip('off', () => { test('never', () => {}); });
        describe('why', { skip: 'reason' }, () => {});
        describe.todo('planned');
        describe('outer', () => { describe.skip('inner', () => {}); });
        test('works', () => {});`,
    },
  });
  assert.deepEqual(
    results.map(({ passed }) => passed),
    [true, true],
  );
  assert.deepEqual(
    tests.map(({ name, status }) => [name, status]),
    [
      ['off', 'skipped'],
      ['off', 'skipped'],
      ['why', 'skipped'],
      ['planned', 'skipped'],
      ['outer > inner', 'skipped'],
      ['works', 'passed'],
    ],
  );
});

void test('a suite whose tests are reported is not', bounded, async t => {
  const { tests } = await run(t, {
    files: {
      'a.test.js': `const { describe, test } = require('node:test');
        describe.todo('passes', () => { test('one', () => {}); });
        describe.todo('fails', () => {
          test('two', () => { throw new Error('not yet'); });
        });
        describe('skips', () => { test.skip('three', () => {}); });`,
    },
  });
  assert.deepEqual(
    tests.map(({ name }) => name),
    ['passes > one', 'fails > two', 'skips > three'],
  );
});

void test('a thrown value that is no error is reported after stderr output', bounded, async t => {
  const { tests, stderr } = await run(t, {
    files: {
      'a.test.js': `const { test } = require('node:test');
        const pause = () => new Promise(resolve => setTimeout(resolve, 100));
        test('string', async () => {
          console.error('noise');
          await pause();
          throw 'boom';
        });
        test('number', async () => {
          console.error('noise');
          await pause();
          throw 42;
        });`,
    },
  });
  assert.deepEqual(
    tests.map(({ message }) => message),
    ['boom', '42'],
  );
  assert.match(stderr.join('\n'), /boom/);
});

void test('a file that Node never ran does not pass', bounded, async t => {
  for (const option of ['--version', '-v', '--help', '--v8-options']) {
    const { results, tests, stderr } = await run(t, {
      script: `node --test ${option} a.test.js`,
      files: { 'a.test.js': passing },
    });
    assert.equal(results[0]!.passed, false, option);
    assert.deepEqual(statuses(tests), { 'a.test.js': 'failed' });
    assert.match(tests[0]!.message ?? '', /did not run the file/);
    assert.match(stderr.join('\n'), /a\.test\.js: .*\n.*did not run the file/);
  }
});

void test('a file that ran without running a test passes', bounded, async t => {
  const { results, stdout } = await run(t, {
    script: 'node --test --test-name-pattern=other',
    files: {
      'empty.test.js': '',
      'exits.test.js': "process.stdout.write('no newline'); process.exit(0);",
      'filtered.test.js': passing,
      'suite.test.js': "require('node:test').describe('empty', () => {});",
    },
  });
  assert.deepEqual(
    results.map(({ passed }) => passed),
    [true, true, true, true],
  );
  assert.deepEqual(stdout, ['no newline']);
});

for (const option of [
  '--test-isolation=none',
  '--test-isolation none',
  '--experimental-test-isolation=none',
  '--test-rerun-failures=state.json',
  '--test-global-setup ./setup.js',
]) {
  void test(`does not claim a command with ${option}, and says why`, async t => {
    const script = `node ${option} --test`;
    const files = { 'a.test.js': passing };
    const { plan, stderr } = await setUp(t, { script, files });
    assert.equal(await plan(), undefined);
    assert.equal(stderr.length, 1);
    for (const text of [`"${script}"`, `"${option}"`]) {
      assert.ok(stderr[0]!.includes(text), stderr[0]);
    }
    const covering = await setUp(t, { script, files, options: { covers: () => true } });
    assert.equal((await covering.plan())?.units.length, 1);
    assert.deepEqual(covering.stderr, []);
  });
}

void test('claims a command that asks for process isolation', async t => {
  const { plan, stderr } = await setUp(t, {
    script: 'node --test --test-isolation=process',
    files: { 'a.test.js': passing },
  });
  assert.equal((await plan())?.units.length, 1);
  assert.deepEqual(stderr, []);
});

void test('names a command that matches nothing beside one that does', async t => {
  const script = "node --test 'a/*.js' && node --test 'b/*.js'";
  const some = await setUp(t, { script, files: { 'a/one.js': '' } });
  await some.plan();
  assert.deepEqual(some.stderr, [
    'node-test: no test files matched "node --test \'b/*.js\'"',
  ]);
  // The worker says so for a plan without any file.
  const none = await setUp(t, { script, files: {} });
  await none.plan();
  assert.deepEqual(none.stderr, []);
});

void test('a long message is not cut inside a character', bounded, async t => {
  const { tests, stderr } = await run(t, {
    files: {
      'a.test.js': `require('node:test').test('long', () => {
        throw new Error('x' + '😀'.repeat(8192));
      });`,
    },
  });
  assert.match(tests[0]!.message ?? '', /^x😀/);
  for (const text of [tests[0]!.message ?? '', ...stderr]) {
    assert.doesNotMatch(text, /\p{Surrogate}/u);
  }
});
