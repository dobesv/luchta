// Proves a packed @dobesv/luchta-workers tarball works once installed.
// Usage: node scripts/smoke-tarball.mjs <tarball>
// It runs from a plain checkout, so it must not import the package or anything
// outside Node's built-ins.
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const packageName = '@dobesv/luchta-workers';
const packageDir = fileURLToPath(new URL('..', import.meta.url));

const fail = (message) => {
  throw new Error(message);
};

/** Runs a command and returns its stdout, failing with both streams. */
const run = (command, args, options = {}) => {
  const result = spawnSync(command, args, {
    encoding: 'utf8',
    timeout: 120_000,
    ...options,
  });
  if (result.error || result.status !== 0) {
    fail(
      [
        `${[command, ...args].join(' ')} failed: ` +
          (result.error?.message ?? `exit ${result.status ?? result.signal}`),
        result.stdout,
        result.stderr,
      ]
        .filter(Boolean)
        .join('\n'),
    );
  }
  return result.stdout;
};

const node = (args, options) => run(process.execPath, args, options);

// `npm run` names its own CLI, which avoids spawning npm.cmd on Windows.
const npm = (args, options) =>
  process.env.npm_execpath
    ? node([process.env.npm_execpath, ...args], options)
    : run('npm', args, options);

const checkContents = (tarball) => {
  const paths = run('tar', ['-tzf', tarball]).split('\n').filter(Boolean);
  const unexpected = paths.filter(
    (path) =>
      !(
        path === 'package/package.json' ||
        path === 'package/LICENSE' ||
        path.startsWith('package/dist/')
      ) ||
      path.includes('.test.') ||
      path.includes('workerHarness') ||
      path.includes('fixtures'),
  );
  if (unexpected.length > 0) {
    fail(`unexpected files in the tarball:\n${unexpected.join('\n')}`);
  }
  for (const required of [
    'package/package.json',
    'package/LICENSE',
    'package/dist/index.js',
    'package/dist/index.d.ts',
  ]) {
    if (!paths.includes(required)) fail(`${required} is missing`);
  }
};

const checkVersion = (tarball) => {
  const manifest = JSON.parse(
    run('tar', ['-xzOf', tarball, 'package/package.json']),
  );
  if (!manifest.version || manifest.version === '0.0.0') {
    fail(`packed package.json has version ${manifest.version}`);
  }
};

const checkInstall = (tarball, consumer) => {
  writeFileSync(
    join(consumer, 'package.json'),
    JSON.stringify({ private: true, type: 'module' }),
  );
  npm(['install', '--no-audit', '--no-fund', tarball], { cwd: consumer });
};

const workerSource = `
import { runWorkerMain } from '${packageName}';

runWorkerMain({
  async run(_request, ctx) {
    console.log('stray');
    ctx.stdout('hello');
    return 0;
  },
});
`;

/** What the worker in `file` prints, up to its exit, for one `request`. */
const answerOf = (consumer, file, request) =>
  new Promise((done, failed) => {
    const child = spawn(process.execPath, [file], {
      cwd: consumer,
      timeout: 30_000,
    });
    let stdout = '';
    let stderr = '';
    child.stderr.setEncoding('utf8').on('data', (chunk) => {
      stderr += chunk;
    });
    child.stdout.setEncoding('utf8').on('data', (chunk) => {
      stdout += chunk;
      // Without more input a worker shuts down, and gives up on what it runs.
      if (stdout.includes('"type":"done"')) child.stdin.end();
    });
    child.on('error', failed);
    child.on('close', (code, signal) => {
      if (code === 0) {
        done(stdout);
      } else {
        failed(new Error(`${file} ended with ${code ?? signal}:\n${stdout}${stderr}`));
      }
    });
    child.stdin.on('error', () => {}); // It ended early, which `close` reports.
    child.stdin.write(`${JSON.stringify(request)}\n`);
  });

/** Runs `file` as a worker for one `request` and returns what it answered. */
const runWorkerFile = async (consumer, file, source, request) => {
  writeFileSync(join(consumer, file), source);
  const stdout = await answerOf(consumer, file, request);
  const messages = stdout
    .split('\n')
    .filter(Boolean)
    .map((line) => {
      try {
        return JSON.parse(line);
      } catch {
        return fail(`worker wrote a non-JSON line to stdout: ${line}`);
      }
    });
  const last = messages.at(-1);
  if (last?.type !== 'done' || last.exitCode !== 0) {
    fail(`last message is not a successful done:\n${stdout}`);
  }
  return { messages, stdout };
};

const checkWorkerRun = async (consumer) => {
  const request = { type: 'run', id: 'smoke', command: 'smoke' };
  const { messages, stdout } = await runWorkerFile(
    consumer,
    'worker.js',
    workerSource,
    request,
  );
  const logged = messages.some(
    (message) =>
      message.type === 'log' &&
      message.stream === 'stdout' &&
      message.line === 'hello',
  );
  if (!logged) fail(`no log message for 'hello' in:\n${stdout}`);
};

const testRunnerSource = `
import { runWorkerMain } from '${packageName}';
import { createTestRunnerWorker, nodeTestRunner } from '${packageName}/test-runner';

runWorkerMain(createTestRunnerWorker({ runners: [nodeTestRunner()] }));
`;

const checkTestRun = async (consumer) => {
  const cwd = join(consumer, 'tested');
  mkdirSync(cwd);
  writeFileSync(
    join(cwd, 'package.json'),
    JSON.stringify({ name: 'tested', scripts: { test: 'node --test' } }),
  );
  writeFileSync(
    join(cwd, 'sum.test.js'),
    "require('node:test').test('adds', () => {});\n",
  );
  const request = { type: 'run', id: 'tested#test', command: 'test', cwd };
  const { messages, stdout } = await runWorkerFile(
    consumer,
    'test-runner.js',
    testRunnerSource,
    request,
  );
  const report = messages.find(
    (message) => message.type === 'report' && message.filename === 'report.ctrf.json',
  );
  if (!report) fail(`no CTRF report in:\n${stdout}`);
  const tests = JSON.parse(report.content).results.tests.map(
    ({ name, status }) => `${status} ${name}`,
  );
  if (tests.join() !== 'passed sum.test.js › adds') {
    fail(`the report has other tests than expected: ${tests.join()}`);
  }
};

const checkSubpathImports = (consumer) => {
  // `test-runner` also proves the package's dependencies were installed.
  const source = `
await import('${packageName}/sarif');
const testing = await import('${packageName}/testing');
const testRunner = await import('${packageName}/test-runner');
for (const name of ['createTestRunnerWorker', 'nodeTestRunner']) {
  if (typeof testRunner[name] !== 'function') {
    throw new Error(\`test-runner exports no function \${name}\`);
  }
}
if (typeof testing.createRunnerTestContext !== 'function') {
  throw new Error('testing exports no function createRunnerTestContext');
}
`;
  node(['--input-type=module', '--eval', source], { cwd: consumer });
};

const consumerSource = `
import { runWorkerMain, type Worker } from '${packageName}';
import { findRepoRoot, relativizeSarifUris } from '${packageName}/sarif';
import {
  createTestRunnerWorker,
  nodeTestRunner,
  type TestRunner,
} from '${packageName}/test-runner';
import {
  createRunnerTestContext,
  driveSubtaskWorker,
  type RunnerTestContext,
  type RunnerTestContextOptions,
} from '${packageName}/testing';

export const helpers = {
  driveSubtaskWorker,
  findRepoRoot,
  relativizeSarifUris,
};

const echoRunner: TestRunner = {
  name: 'echo',
  plan(task) {
    const commands = task.commands.filter(({ words }) => words[0] === 'echo');
    if (commands.length === 0) return undefined;
    return {
      commands,
      units: commands.map(({ text }) => ({
        file: task.target.cwd,
        kind: 'echo',
        async run(ctx) {
          const { code } = await ctx.runChild('sh', ['-c', text], {
            cwd: task.target.cwd,
            env: task.target.env,
            onStdoutLine: (line) => ctx.stdout(line),
          });
          const passed = code === 0;
          return {
            file: task.target.cwd,
            passed,
            tests: [{ name: text, status: passed ? 'passed' : 'failed' }],
            durationMs: 0,
          };
        },
      })),
    };
  },
};

export const planEcho = async (options: RunnerTestContextOptions) => {
  const context: RunnerTestContext = await createRunnerTestContext(options);
  const plan = await echoRunner.plan(context.task, context.ctx);
  const result = await plan?.units[0]?.run(context.ctx);
  return { passed: result?.passed, lines: context.stdout };
};

export const testWorker: Worker = createTestRunnerWorker({
  runners: [echoRunner, nodeTestRunner()],
});

const worker: Worker = {
  async run(request, ctx) {
    ctx.stdout(request.command);
    return 0;
  },
};

runWorkerMain(worker);
`;

// No --skipLibCheck: the shipped declarations have to type-check themselves.
const checkTypes = (consumer) => {
  writeFileSync(join(consumer, 'consumer.ts'), consumerSource);
  node(
    [
      join(packageDir, 'node_modules/typescript/bin/tsc'),
      '--noEmit',
      '--module',
      'nodenext',
      '--moduleResolution',
      'nodenext',
      '--strict',
      // The scratch project has no @types/node of its own.
      '--typeRoots',
      join(packageDir, 'node_modules/@types'),
      '--types',
      'node',
      'consumer.ts',
    ],
    { cwd: consumer },
  );
};

const main = async () => {
  const argument = process.argv[2] ?? fail('usage: smoke-tarball.mjs <tarball>');
  // `npm run` changes into the package; resolve against where the user was.
  const tarball = resolve(process.env.INIT_CWD ?? process.cwd(), argument);
  const consumer = mkdtempSync(join(tmpdir(), 'luchta-workers-smoke-'));
  const checks = [
    ['tarball contents', () => checkContents(tarball)],
    ['packed version', () => checkVersion(tarball)],
    ['npm install', () => checkInstall(tarball, consumer)],
    ['worker run', () => checkWorkerRun(consumer)],
    ['test run', () => checkTestRun(consumer)],
    ['subpath imports', () => checkSubpathImports(consumer)],
    ['consumer type-check', () => checkTypes(consumer)],
  ];
  try {
    for (const [name, check] of checks) {
      try {
        await check();
      } catch (error) {
        fail(`check "${name}" failed: ${error.message}`);
      }
      console.log(`ok - ${name}`);
    }
  } finally {
    rmSync(consumer, { recursive: true, force: true });
  }
};

try {
  await main();
} catch (error) {
  console.error(`smoke: ${error.message}`);
  process.exitCode = 1;
}
