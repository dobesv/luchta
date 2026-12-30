import assert from 'node:assert/strict';
import { existsSync, realpathSync } from 'node:fs';
import {
  mkdir,
  mkdtemp,
  readdir,
  readFile,
  rm,
  writeFile,
} from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test, { type TestContext } from 'node:test';
import { buildTestTask } from '../script/buildTestTask.ts';
import {
  fakeContext,
  testPackage,
  waitUntil,
} from '../testing/workerHarness.ts';
import type { FileResult, TestRunner } from '../types.ts';
import {
  nodeTestRunner,
  type NodeTestRunnerOptions,
} from './nodeTestRunner.ts';

const bounded = { timeout: 60_000 };

const sum = `exports.add = (a, b) => a + b;
exports.unused = () => {
  return 0;
};
`;

const testing = (source: string, call: string): string =>
  `const assert = require('node:assert');
  const source = require('${source}');
  require('node:test').test('uses it', () => { assert.ok(${call}); });\n`;

const sumFiles = {
  'src/sum.js': sum,
  'a.test.js': testing('./src/sum.js', 'source.add(1, 2)'),
};

interface Written {
  [file: string]: {
    s: Record<string, number>;
    f: Record<string, number>;
  };
}

const report = async (
  cwd: string,
  directory = 'coverage/node-test',
): Promise<Written> =>
  JSON.parse(
    await readFile(path.join(cwd, directory, 'coverage-final.json'), 'utf8'),
  ) as Written;

const setUp = async (
  t: TestContext,
  files: Record<string, string> = sumFiles,
  script = 'node --test',
) => {
  // Coverage names files by their real paths, and a temp directory can be a link.
  const cwd = realpathSync(await testPackage(t, script, files));
  const context = fakeContext();
  /** Plans, runs and finishes the package, as the worker does. */
  const run = async (
    runner: TestRunner,
    env: Record<string, string> = { COVERAGE: '1' },
  ): Promise<FileResult[]> => {
    // Node collects coverage under the child's temp directory, and fails the
    // file when it can't write there.
    const task = await buildTestTask({
      cwd,
      taskArgs: ['test'],
      env: { TMPDIR: tmpdir(), ...env },
    });
    const plan = (await runner.plan(task, context.ctx))!;
    const results: FileResult[] = [];
    for (const unit of plan.units) {
      results.push(await unit.run(context.ctx));
    }
    await plan.finish?.(results);
    return results;
  };
  return { ...context, cwd, run };
};

/** Makes `os.tmpdir()` a directory of this test's own. */
const privateTmpdir = async (t: TestContext): Promise<string> => {
  const directory = await mkdtemp(path.join(tmpdir(), 'luchta-cov-tmp-'));
  const previous = process.env.TMPDIR;
  process.env.TMPDIR = directory;
  t.after(async () => {
    if (previous === undefined) {
      delete process.env.TMPDIR;
    } else {
      process.env.TMPDIR = previous;
    }
    await rm(directory, { force: true, recursive: true });
  });
  return directory;
};

void test('writes the coverage of a package’s sources', bounded, async t => {
  const { cwd, run, stderr } = await setUp(t);
  const stale = path.join(cwd, 'coverage/node-test/old.json');
  await mkdir(path.dirname(stale), { recursive: true });
  await writeFile(stale, '{}');
  const temporary = await privateTmpdir(t);

  const [result] = await run(nodeTestRunner());

  assert.equal(result!.passed, true);
  const written = await report(cwd);
  const covered = written[path.join(cwd, 'src/sum.js')];
  assert.ok(covered, Object.keys(written).join());
  assert.ok(Object.values(covered.s).some(hits => hits > 0));
  assert.ok(Object.values(covered.s).some(hits => hits === 0));
  assert.equal(existsSync(stale), false);
  assert.deepEqual(await readdir(temporary), []);
  assert.deepEqual(stderr, []);
});

void test('the COVERAGE variable and the command decide', bounded, async t => {
  const { cwd, run } = await setUp(t);
  const directory = path.join(cwd, 'coverage');
  const off: Record<string, string>[] = [
    {},
    { COVERAGE: '' },
    { COVERAGE: '0' },
    { COVERAGE: 'false' },
  ];
  for (const env of off) {
    await run(nodeTestRunner(), env);
    assert.equal(existsSync(directory), false, JSON.stringify(env));
  }
  const never = { coverage: { enabled: () => false } };
  await run(nodeTestRunner(never), { COVERAGE: '1' });
  assert.equal(existsSync(directory), false);
  await run(nodeTestRunner({ coverage: { enabled: () => true } }), {});
  assert.equal(existsSync(directory), true);

  const script = 'node --test --experimental-test-coverage';
  const flagged = await setUp(t, sumFiles, script);
  await flagged.run(nodeTestRunner(), {});
  assert.ok((await report(flagged.cwd))[path.join(flagged.cwd, 'src/sum.js')]);
});

void test('writes to the directory it is given', bounded, async t => {
  const { cwd, run } = await setUp(t);
  await run(nodeTestRunner({ coverage: { directory: 'dist/cov' } }));
  assert.ok((await report(cwd, 'dist/cov'))[path.join(cwd, 'src/sum.js')]);
  assert.equal(existsSync(path.join(cwd, 'coverage')), false);
});

const threeSources = {
  'src/sum.js': sum,
  'src/skipped.js': 'exports.one = 1;\n',
  'lib/other.js': 'exports.two = 2;\n',
  'a.test.js': `require('./src/sum.js'); require('./src/skipped.js');
    require('./lib/other.js');
    require('node:test').test('prints', () => {
      console.log(JSON.stringify(
        process.execArgv
          .filter(arg => /^--test-coverage-(in|ex)clude=/.test(arg))
          .sort(),
      ));
    });\n`,
};

void test(
  'includes and excludes what the command or the options say',
  bounded,
  async t => {
    const script =
      'node --test --experimental-test-coverage ' +
      "--test-coverage-include 'src/**' " +
      '--test-coverage-exclude=src/skipped.js';
    const names = async (options?: NodeTestRunnerOptions) => {
      const { cwd, run, stdout } = await setUp(t, threeSources, script);
      await run(nodeTestRunner(options));
      return {
        args: JSON.parse(stdout.at(-1)!) as string[],
        files: Object.keys(await report(cwd))
          .map(file => path.relative(cwd, file).replaceAll(path.sep, '/'))
          .sort(),
      };
    };

    assert.deepEqual(await names(), {
      args: [
        '--test-coverage-exclude=src/skipped.js',
        '--test-coverage-include=src/**',
      ],
      files: ['src/sum.js'],
    });
    assert.deepEqual(
      await names({ coverage: { include: ['lib/**'], exclude: [] } }),
      { args: ['--test-coverage-include=lib/**'], files: ['lib/other.js'] },
    );
  },
);

void test('merges the files that cover one source', bounded, async t => {
  const { cwd, run } = await setUp(t, {
    ...sumFiles,
    'b.test.js': testing('./src/sum.js', 'source.unused() === 0'),
  });
  await run(nodeTestRunner({ coverage: { include: ['src/**'] } }));
  const written = await report(cwd);
  assert.deepEqual(Object.keys(written), [path.join(cwd, 'src/sum.js')]);
  // Either file alone leaves one of the functions' lines unrun.
  const [covered] = Object.values(written);
  assert.ok(Object.values(covered!.s).every(hits => hits > 0));
});

void test(
  'writes coverage too large for one line of output',
  bounded,
  async t => {
    const lines = Array.from(
      { length: 4000 },
      (_, i) => `exports.v${i} = ${i};`,
    );
    const { cwd, run, stderr } = await setUp(t, {
      'src/large.js': lines.join('\n'),
      'a.test.js': testing('./src/large.js', 'source.v1'),
    });
    await run(nodeTestRunner());
    const covered = (await report(cwd))[path.join(cwd, 'src/large.js')]!;
    assert.ok(Buffer.byteLength(JSON.stringify(covered)) > 65_536);
    assert.equal(Object.keys(covered.s).length, lines.length);
    assert.deepEqual(stderr, []);
  },
);

void test(
  'a later run does not see an earlier run’s coverage',
  bounded,
  async t => {
    const { cwd, run } = await setUp(t, {
      ...sumFiles,
      'src/other.js': 'exports.two = 2;\n',
    });
    const runner = nodeTestRunner();
    await run(runner);
    await rm(path.join(cwd, 'coverage'), { recursive: true });
    await run(runner, {});
    assert.equal(existsSync(path.join(cwd, 'coverage')), false);

    await writeFile(
      path.join(cwd, 'a.test.js'),
      testing('./src/other.js', 'source.two'),
    );
    await run(runner);
    assert.equal((await report(cwd))[path.join(cwd, 'src/sum.js')], undefined);
  },
);

void test(
  'two plans of one package keep their coverage apart',
  bounded,
  async t => {
    const { cwd, ctx } = await setUp(t, {
      'package.json': JSON.stringify({
        scripts: {
          test: 'node --test a.test.js',
          'test:int': 'node --test b.test.js',
        },
      }),
      'src/a.js': 'exports.a = 1;\n',
      'src/b.js': 'exports.b = 2;\n',
      'a.test.js': testing('./src/a.js', 'source.a'),
      'b.test.js': testing('./src/b.js', 'source.b'),
    });
    const runner = nodeTestRunner({ coverage: { include: ['src/**'] } });
    const planFor = async (script: string) => {
      const env = { COVERAGE: '1', TMPDIR: tmpdir() };
      const task = await buildTestTask({ cwd, taskArgs: [script], env });
      return (await runner.plan(task, ctx))!;
    };
    const sources = async () => Object.keys(await report(cwd));

    const first = await planFor('test');
    const second = await planFor('test:int');
    const firstResult = await first.units[0]!.run(ctx);
    const secondResult = await second.units[0]!.run(ctx);

    await first.finish!([firstResult]);
    assert.deepEqual(await sources(), [path.join(cwd, 'src/a.js')]);
    await second.finish!([secondResult]);
    assert.deepEqual(await sources(), [path.join(cwd, 'src/b.js')]);
  },
);

void test('finishing without results writes nothing', bounded, async t => {
  const { cwd, ctx } = await setUp(t);
  const task = await buildTestTask({
    cwd,
    taskArgs: ['test'],
    env: { COVERAGE: '1' },
  });
  const plan = await nodeTestRunner().plan(task, ctx);
  await plan!.finish!([]);
  assert.equal(existsSync(path.join(cwd, 'coverage')), false);
});

void test(
  'an unwritable directory costs only the coverage',
  bounded,
  async t => {
    const { run, stderr } = await setUp(t, { ...sumFiles, coverage: '' });
    const [result] = await run(nodeTestRunner());
    assert.equal(result!.passed, true);
    assert.equal(stderr.length, 1);
    assert.match(stderr[0]!, /Could not write node:test coverage/);
  },
);

void test(
  'aborting a file leaves nothing of the runner’s behind',
  bounded,
  async t => {
    const { cwd, ctx, stdout, stderr, abort } = await setUp(t, {
      'a.test.js': "console.log('up'); setInterval(() => {}, 1000);",
    });
    const temporary = await privateTmpdir(t);
    const task = await buildTestTask({
      cwd,
      taskArgs: ['test'],
      env: { COVERAGE: '1', TMPDIR: temporary },
    });
    const plan = (await nodeTestRunner().plan(task, ctx))!;
    const running = plan.units[0]!.run(ctx);
    await waitUntil(() => stdout.length > 0);
    abort();
    await plan.finish!([await running]);

    const left = await readdir(temporary);
    // Node's own directory stays behind when it is killed.
    assert.deepEqual(left.filter(name => name.startsWith('luchta-')), []);
    assert.equal(existsSync(path.join(cwd, 'coverage')), false);
    assert.ok(!stderr.join('\n').includes('coverage'), stderr.join('\n'));
  },
);

void test(
  'a COVERAGE assignment in the script decides over the task’s',
  bounded,
  async t => {
    const on = await setUp(t, sumFiles, 'COVERAGE=1 node --test');
    await on.run(nodeTestRunner(), {});
    assert.ok((await report(on.cwd))[path.join(on.cwd, 'src/sum.js')]);

    const off = await setUp(t, sumFiles, 'COVERAGE=0 node --test');
    await off.run(nodeTestRunner(), { COVERAGE: '1' });
    assert.equal(existsSync(path.join(off.cwd, 'coverage')), false);
  },
);

void test(
  'counts functions on one line apart across test files',
  bounded,
  async t => {
    const { cwd, run } = await setUp(t, {
      'src/pick.js': 'exports.pick = [x => x, y => y];\n',
      'a.test.js': testing('./src/pick.js', 'source.pick[0](1)'),
      'b.test.js': testing('./src/pick.js', 'source.pick[0](2)'),
    });
    await run(nodeTestRunner({ coverage: { include: ['src/**'] } }));

    const written = (await report(cwd))[path.join(cwd, 'src/pick.js')]!;
    const hits = Object.values(written.f);
    assert.equal(hits.length, 2);
    assert.equal(hits.filter(count => count > 0).length, 1);
  },
);
