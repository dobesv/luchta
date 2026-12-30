import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { tmpdir } from 'node:os';
import { PassThrough } from 'node:stream';
import test, { type TestContext } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import type { ChildRunOptions } from '../types.ts';
import { createChildRunner } from './createChildRunner.ts';

const createJob = (controller = new AbortController()) => {
  const stdout: string[] = [];
  const stderr: string[] = [];
  return {
    controller,
    signal: controller.signal,
    stdoutLines: stdout,
    stderrLines: stderr,
    stdout: (line: string) => void stdout.push(line),
    stderr: (line: string) => void stderr.push(line),
  };
};

/** The first number a child prints: the pid it is reporting. */
const reportedPid = () => {
  let onStdoutLine: (line: string) => void = () => {};
  const pid = new Promise<number>(resolve => {
    onStdoutLine = line => resolve(Number(line));
  });
  return { pid, onStdoutLine };
};

const runScript = (
  script: string,
  options: Partial<ChildRunOptions> = {},
  job = createJob(),
  runner = createChildRunner(),
) =>
  runner.runChild(job, process.execPath, ['-e', script], {
    cwd: tmpdir(),
    env: {},
    ...options,
  });

const sleep = 'setTimeout(() => {}, 30_000);';

const isAlive = (pid: number): boolean => {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    assert.equal((error as NodeJS.ErrnoException).code, 'ESRCH');
    return false;
  }
};

const waitUntilGone = async (pid: number): Promise<void> => {
  const deadline = Date.now() + 3000;
  while (isAlive(pid)) {
    assert.ok(Date.now() < deadline, `process ${pid} is still running`);
    await new Promise(resolve => setTimeout(resolve, 20));
  }
};

/** Starts a child on `runner` that reports its pid and then sleeps. */
const startSleeper = async (
  runner: ReturnType<typeof createChildRunner>,
  setup = '',
) => {
  const { pid, onStdoutLine } = reportedPid();
  const result = runScript(
    `${setup} console.log(process.pid); ${sleep}`,
    { onStdoutLine },
    createJob(),
    runner,
  );
  return { pid: await pid, result };
};

void test('the child gets exactly the environment passed in', async () => {
  const job = createJob();
  process.env.LEAK_CHECK = '1';
  try {
    const result = await runScript(
      'const { LEAK_CHECK, ONLY, NODE_TEST_CONTEXT } = process.env;' +
        'console.log(`${LEAK_CHECK} ${ONLY} ${NODE_TEST_CONTEXT}`)',
      {
        env: {
          ONLY: 'x',
          PATH: process.env.PATH ?? '',
          NODE_TEST_CONTEXT: 'child-v8',
        },
      },
      job,
    );
    assert.equal(result.code, 0);
    assert.deepEqual(job.stdoutLines, ['undefined x undefined']);
  } finally {
    delete process.env.LEAK_CHECK;
  }
});

void test('the exit code of the child is returned', async () => {
  const result = await runScript('process.exit(3)');
  assert.equal(result.code, 3);
  assert.equal(result.error, undefined);
  assert.equal(result.signal, undefined);
  assert.ok(result.pid);
});

void test('a child that cannot be started becomes a failed result', async () => {
  const result = await createChildRunner().runChild(
    createJob(),
    'no-such-command-for-this-test',
    [],
    { cwd: tmpdir(), env: {} },
  );
  assert.equal(result.code, 1);
  assert.match(result.error?.message ?? '', /ENOENT/);
});

void test('arguments spawn rejects outright become a failed result', async () => {
  const result = await createChildRunner().runChild(createJob(), '', [], {
    cwd: tmpdir(),
    env: {},
  });
  assert.equal(result.code, 1);
  assert.ok(result.error);
});

void test('a child that outlives its deadline is killed', async () => {
  const started = performance.now();
  const result = await runScript(sleep, { timeoutMs: 200 });
  assert.equal(result.code, 1);
  assert.match(result.error?.message ?? '', /Timed out after 200ms/);
  assert.ok(performance.now() - started < 5000);
});

void test('aborting kills the whole process group', async () => {
  const job = createJob();
  const grandchild = reportedPid();
  const result = runScript(
    "const { spawn } = require('node:child_process');" +
      `const child = spawn(process.execPath, ['-e', '${sleep}'], { stdio: 'ignore' });` +
      `console.log(child.pid); ${sleep}`,
    { onStdoutLine: grandchild.onStdoutLine },
    job,
  );
  const pid = await grandchild.pid;
  job.controller.abort();
  const { code, signal } = await result;
  assert.equal(code, 1);
  assert.equal(signal, 'SIGTERM');
  await waitUntilGone(pid);
});

/**
 * Runs a child that starts another process with `spawnOptions`, prints its pid
 * and an unfinished line, and then runs `rest`. The other process outlives most
 * failures of these tests, so it is killed at the end of each.
 */
const runParent = (
  t: TestContext,
  spawnOptions: string,
  rest: string,
  options: Partial<ChildRunOptions> = {},
) => {
  const job = createJob();
  const { pid, onStdoutLine } = reportedPid();
  t.after(async () => {
    const started = await Promise.race([pid, delay(0, undefined)]);
    if (started !== undefined && isAlive(started)) {
      process.kill(started, 'SIGKILL');
    }
  });
  const result = runScript(
    "const { spawn } = require('node:child_process');" +
      `const other = spawn(process.execPath, ['-e', '${sleep}'], ${spawnOptions});` +
      `other.unref(); process.stdout.write(other.pid + '\\nunfinished'); ${rest}`,
    { ...options, onStdoutLine },
    job,
  );
  return { job, pid, result };
};

const posixOnly = { skip: process.platform === 'win32' };
// A process group of its own, holding the child's stdout open.
const escaped = "{ detached: true, stdio: ['ignore', 'inherit', 'ignore'] }";

void test('a deadline does not wait for a process that escaped the group', posixOnly, async t => {
  const { job, pid, result } = runParent(t, escaped, sleep, { timeoutMs: 3000 });
  const { code, error } = await result;
  assert.equal(code, 1);
  assert.match(error?.message ?? '', /Timed out after 3000ms/);
  assert.ok(isAlive(await pid), 'settled while the other process held the pipe');
  assert.equal(job.stdoutLines.at(-1), 'unfinished');
});

void test('an abort does not wait for a process that escaped the group', posixOnly, async t => {
  const { job, pid, result } = runParent(t, escaped, sleep);
  const other = await pid;
  job.controller.abort();
  const { code, signal } = await result;
  assert.equal(code, 1);
  assert.equal(signal, 'SIGTERM');
  assert.ok(isAlive(other), 'settled while the other process held the pipe');
  assert.equal(job.stdoutLines.at(-1), 'unfinished');
});

void test('a process left in the group is killed when the child ends', posixOnly, async t => {
  const { pid, result } = runParent(t, "{ stdio: 'ignore' }", '');
  const { code, error } = await result;
  assert.equal(code, 0);
  assert.equal(error, undefined);
  await waitUntilGone(await pid);
});

void test('a job that is already aborted has its child killed', async () => {
  const job = createJob();
  job.controller.abort();
  const result = await runScript(sleep, {}, job);
  assert.equal(result.code, 1);
  assert.equal(result.signal, 'SIGTERM');
});

void test('terminateAll leaves the children of another runner running', async () => {
  const first = createChildRunner();
  const second = createChildRunner();
  const one = await startSleeper(first);
  const two = await startSleeper(second);
  try {
    first.terminateAll();
    assert.equal((await one.result).signal, 'SIGTERM');
    // A child signalled but not yet reaped still looks alive, so give it time.
    const other = await Promise.race([two.result, delay(200, 'running')]);
    assert.equal(other, 'running');
  } finally {
    second.terminateAll();
    await two.result;
  }
});

void test('a child that ignores SIGTERM is killed with SIGKILL', async () => {
  const runner = createChildRunner();
  const child = await startSleeper(runner, "process.on('SIGTERM', () => {});");
  runner.terminateAll();
  assert.equal((await child.result).signal, 'SIGKILL');
});

void test('a line over 64KB is not passed on whole', async () => {
  const job = createJob();
  const result = await runScript(
    "process.stdout.write('x'.repeat(70000))",
    {},
    job,
  );
  assert.equal(result.code, 0);
  assert.deepEqual(job.stdoutLines, [
    `${'x'.repeat(4096)} [output line exceeded 65536 bytes; 65904 bytes omitted]`,
  ]);
});

void test('only lines the parsers leave unhandled are passed on', async () => {
  const job = createJob();
  const handled: string[] = [];
  const result = await runScript(
    "console.log('protocol'); console.log('human output');" +
      "console.error('stderr protocol'); console.error('stderr human')",
    {
      onStderrLine: line => line === 'stderr protocol',
      onStdoutLine: line => {
        if (line !== 'protocol') {
          return false;
        }
        handled.push(line);
        return true;
      },
    },
    job,
  );
  assert.equal(result.code, 0);
  assert.deepEqual(result.stderr, ['stderr human']);
  assert.deepEqual(handled, ['protocol']);
  assert.deepEqual(job.stdoutLines, ['human output']);
  assert.deepEqual(job.stderrLines, ['stderr human']);
});

void test('the result keeps the last 20 stderr lines', async () => {
  const job = createJob();
  const result = await runScript(
    'for (let i = 1; i <= 25; i++) console.error(i)',
    {},
    job,
  );
  assert.equal(job.stderrLines.length, 25);
  assert.deepEqual(result.stderr, job.stderrLines.slice(5));
});

/** A runner whose `spawn` returns a stand-in child with no process behind it. */
const fakeRunner = (streams: { stdout?: PassThrough; stderr?: PassThrough }) => {
  let kills = 0;
  const child = Object.assign(new EventEmitter(), streams, {
    pid: undefined,
    kill: () => {
      kills++;
      return true;
    },
  });
  const runner = createChildRunner(() => {
    return child as unknown as ReturnType<
      NonNullable<Parameters<typeof createChildRunner>[0]>
    >;
  });
  return { child, runner, kills: () => kills };
};

// What `spawn` does when the process is out of file descriptors.
void test('a child with no pipes becomes a failed result', async () => {
  const fake = fakeRunner({});
  const error = new Error('spawn EMFILE');
  process.nextTick(() => fake.child.emit('error', error));
  const job = createJob();

  const result = await fake.runner.runChild(job, 'node', [], {
    cwd: tmpdir(),
    env: {},
    timeoutMs: 10,
  });

  assert.equal(result.code, 1);
  assert.equal(result.error, error);
  // Nothing was left behind to signal the child: no entry in the runner's set,
  // no abort listener, no deadline.
  fake.runner.terminateAll();
  job.controller.abort();
  await delay(30);
  assert.equal(fake.kills(), 0);
});

void test('a broken pipe fails the run with what was read, and nothing later', async () => {
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const fake = fakeRunner({ stdout, stderr });
  const job = createJob();
  const run = fake.runner.runChild(job, 'node', [], { cwd: tmpdir(), env: {} });
  stdout.write('unfinished stdout');
  stderr.write('unfinished stderr');
  await delay(0);

  stdout.emit('error', new Error('read EIO'));
  const result = await run;
  stderr.write('\nlate line\n');
  await delay(0);
  fake.child.emit('close', null, 'SIGTERM');

  assert.equal(result.error?.message, 'read EIO');
  assert.deepEqual(job.stdoutLines, ['unfinished stdout']);
  assert.deepEqual(job.stderrLines, ['unfinished stderr']);
  assert.deepEqual(result.stderr, ['unfinished stderr']);
});

for (const stream of ['stdout', 'stderr'] as const) {
  const option = stream === 'stdout' ? 'onStdoutLine' : 'onStderrLine';
  const fail = () => {
    throw new Error('bad parser');
  };

  void test(`a ${option} that throws ends the child and fails the run`, async () => {
    const { pid, onStdoutLine } = reportedPid();
    const options = {
      onStdoutLine: (line: string) => {
        onStdoutLine(line);
        return stream === 'stdout' ? fail() : true;
      },
      ...(stream === 'stderr' && { onStderrLine: fail }),
    };
    const result = await runScript(
      `console.log(process.pid); setTimeout(() => console.error('up'), 50); ${sleep}`,
      options,
    );
    assert.equal(result.code, 1);
    assert.equal(result.error?.message, 'bad parser');
    await waitUntilGone(await pid);
  });

  void test(`a ${option} that throws on an unfinished last line fails the run`, async () => {
    const result = await runScript(`process.${stream}.write('unfinished')`, {
      [option]: fail,
    });
    assert.equal(result.code, 1);
    assert.equal(result.error?.message, 'bad parser');
  });
}

const exitsCleanly = "process.on('SIGTERM', () => process.exit(0));";

void test('a child that exits with 0 when it is cancelled has not passed', posixOnly, async () => {
  const runner = createChildRunner();
  const stopped = await startSleeper(runner, exitsCleanly);
  runner.terminateAll();

  const job = createJob();
  const { pid, onStdoutLine } = reportedPid();
  const aborted = runScript(
    `${exitsCleanly} console.log(process.pid); ${sleep}`,
    { onStdoutLine },
    job,
  );
  await pid;
  job.controller.abort();

  for (const { code, error } of [await stopped.result, await aborted]) {
    assert.equal(code, 1);
    assert.match(error?.message ?? '', /cancelled/i);
  }
});

for (const timeoutMs of [NaN, 0, -1, 2 ** 31, -Infinity]) {
  void test(`a timeout of ${timeoutMs} is refused before the child starts`, async () => {
    let spawned = false;
    const runner = createChildRunner(() => {
      spawned = true;
      throw new Error('spawned');
    });
    const result = await runScript('', { timeoutMs }, createJob(), runner);
    assert.equal(spawned, false);
    assert.equal(result.code, 1);
    assert.match(
      result.error?.message ?? '',
      new RegExp(`timeoutMs must be .*2147483647, got ${timeoutMs}`),
    );
  });
}

void test('a group is not signalled again once its child has exited', posixOnly, async t => {
  const runner = createChildRunner();
  const child = await startSleeper(runner);
  const kill = t.mock.method(process, 'kill');
  runner.terminateAll();
  await child.result;
  // The process group's id may be another's by now.
  await delay(1200);
  assert.deepEqual(
    kill.mock.calls.map(call => call.arguments),
    [
      [-child.pid, 'SIGTERM'],
      [-child.pid, 'SIGKILL'],
    ],
  );
});

void test('Infinity means no deadline', async () => {
  const result = await runScript('setTimeout(() => {}, 100)', { timeoutMs: Infinity });
  assert.equal(result.code, 0);
  assert.equal(result.error, undefined);
});

void test('a process left in the group does not hold up the result', posixOnly, async t => {
  const { job, pid, result } = runParent(
    t,
    "{ stdio: ['ignore', 'inherit', 'inherit'] }",
    "process.stdout.write('x'.repeat(50_000) + '\\nlast');",
    { timeoutMs: 5000 },
  );
  const { code, error } = await result;
  assert.equal(error, undefined);
  assert.equal(code, 0);
  assert.deepEqual(job.stdoutLines.slice(1).map(line => line.length), [50_010, 4]);
  await waitUntilGone(await pid);
});

void test('a deadline that passes while a child is cancelled is not reported', posixOnly, async () => {
  const job = createJob();
  const { pid, onStdoutLine } = reportedPid();
  const running = runScript(
    `process.on('SIGTERM', () => setTimeout(() => process.exit(0), 700));
     console.log(process.pid); ${sleep}`,
    { onStdoutLine, timeoutMs: 1000 },
    job,
  );
  await pid;
  await delay(400);
  job.controller.abort();
  assert.match((await running).error?.message ?? '', /cancelled/i);
});

void test('a child that was never started leaves no timer behind', async t => {
  const timers = t.mock.method(globalThis, 'setTimeout');
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const fake = fakeRunner({ stdout, stderr });
  const run = fake.runner.runChild(createJob(), 'node', [], { cwd: tmpdir(), env: {} });
  fake.child.emit('error', new Error('spawn ENOENT'));
  assert.equal((await run).error?.message, 'spawn ENOENT');
  await delay(0);
  assert.equal(fake.kills(), 0);
  assert.equal(timers.mock.callCount(), 0);
  assert.ok(stdout.destroyed && stderr.destroyed);
});

void test('a cancelled child that has exited is not waited for longer than its pipes', posixOnly, async t => {
  const { job, pid, result } = runParent(t, escaped, '');
  await pid;
  await delay(500);
  const started = performance.now();
  job.controller.abort();
  const { code } = await result;
  assert.equal(code, 1);
  assert.ok(performance.now() - started < 900);
});

void test('a line of stderr over 64KB is kept in its shortened form', async () => {
  const job = createJob();
  const result = await runScript("process.stderr.write('x'.repeat(70000))", {}, job);
  assert.match(result.stderr[0] ?? '', /^x{4096} \[output line exceeded/);
  assert.deepEqual(result.stderr, job.stderrLines);
});
