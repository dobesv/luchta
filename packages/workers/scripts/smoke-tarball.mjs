// Proves a packed @dobesv/luchta-workers tarball works once installed.
// Usage: node scripts/smoke-tarball.mjs <tarball>
// It runs from a plain checkout, so it must not import the package or anything
// outside Node's built-ins.
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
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

const checkWorkerRun = (consumer) => {
  writeFileSync(join(consumer, 'worker.js'), workerSource);
  const request = { type: 'run', id: 'smoke', command: 'smoke' };
  const stdout = node(['worker.js'], {
    cwd: consumer,
    input: `${JSON.stringify(request)}\n`,
    timeout: 30_000,
  });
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
  const logged = messages.some(
    (message) =>
      message.type === 'log' &&
      message.stream === 'stdout' &&
      message.line === 'hello',
  );
  if (!logged) fail(`no log message for 'hello' in:\n${stdout}`);
  const last = messages.at(-1);
  if (last?.type !== 'done' || last.exitCode !== 0) {
    fail(`last message is not a successful done:\n${stdout}`);
  }
};

const checkSubpathImports = (consumer) => {
  const source = ['sarif', 'testing']
    .map((subpath) => `await import('${packageName}/${subpath}');`)
    .join('\n');
  node(['--input-type=module', '--eval', source], { cwd: consumer });
};

const consumerSource = `
import { runWorkerMain, type Worker } from '${packageName}';
import { findRepoRoot, relativizeSarifUris } from '${packageName}/sarif';
import { driveSubtaskWorker } from '${packageName}/testing';

export const helpers = { driveSubtaskWorker, findRepoRoot, relativizeSarifUris };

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

const main = () => {
  const argument = process.argv[2] ?? fail('usage: smoke-tarball.mjs <tarball>');
  // `npm run` changes into the package; resolve against where the user was.
  const tarball = resolve(process.env.INIT_CWD ?? process.cwd(), argument);
  const consumer = mkdtempSync(join(tmpdir(), 'luchta-workers-smoke-'));
  const checks = [
    ['tarball contents', () => checkContents(tarball)],
    ['packed version', () => checkVersion(tarball)],
    ['npm install', () => checkInstall(tarball, consumer)],
    ['worker run', () => checkWorkerRun(consumer)],
    ['subpath imports', () => checkSubpathImports(consumer)],
    ['consumer type-check', () => checkTypes(consumer)],
  ];
  try {
    for (const [name, check] of checks) {
      try {
        check();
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
  main();
} catch (error) {
  console.error(`smoke: ${error.message}`);
  process.exitCode = 1;
}
