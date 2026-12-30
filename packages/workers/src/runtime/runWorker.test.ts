import assert from 'node:assert/strict';
import { PassThrough, Readable } from 'node:stream';
import { test } from 'node:test';
import { type WorkerResponse } from './protocol.ts';
import { createLimiter, runWorker } from './runWorker.ts';
import type { Worker } from './worker.ts';

const feed = (lines: string[]): Readable =>
  Readable.from(lines.map(l => `${l}\n`));

const sleepMs = (ms: number): Promise<void> =>
  new Promise(resolve => setTimeout(resolve, ms));

const collect = async (
  worker: Worker,
  lines: string[],
): Promise<WorkerResponse[]> => {
  const out: WorkerResponse[] = [];
  await runWorker(worker, {
    input: feed(lines),
    writeLine: text => out.push(JSON.parse(text.trim()) as WorkerResponse),
    idleMs: 0,
  });
  return out;
};

void test('a run job emits its logs then a terminal done', async () => {
  const worker: Worker = {
    run: (_req, ctx) => {
      ctx.stdout('working');
      return Promise.resolve(0);
    },
  };
  const out = await collect(worker, ['{"type":"run","id":"a","command":"x"}']);
  assert.deepEqual(out, [
    { type: 'log', id: 'a', stream: 'stdout', line: 'working' },
    { type: 'done', id: 'a', exitCode: 0 },
  ]);
});

void test('a run job emits progress only when requested', async () => {
  const worker: Worker = {
    run: (_req, ctx) => {
      ctx.progress({ completed: 1, skipped: 0, running: 0, pending: 2 });
      return Promise.resolve(0);
    },
  };
  const legacy = await collect(worker, [
    '{"type":"run","id":"legacy","command":"x"}',
  ]);
  assert.deepEqual(legacy, [{ type: 'done', id: 'legacy', exitCode: 0 }]);

  const negotiated = await collect(worker, [
    '{"type":"run","id":"current","command":"x","progress":true}',
  ]);
  assert.deepEqual(negotiated, [
    {
      type: 'progress',
      id: 'current',
      completed: 1,
      skipped: 0,
      running: 0,
      pending: 2,
    },
    { type: 'done', id: 'current', exitCode: 0 },
  ]);
});

void test('a thrown run still emits a terminal done with exitCode 1 plus a stderr log', async () => {
  const worker: Worker = {
    run: () => Promise.reject(new Error('boom')),
  };
  const out = await collect(worker, ['{"type":"run","id":"b","command":"x"}']);
  assert.equal(out.at(-1)?.type, 'done');
  assert.deepEqual(out.at(-1), { type: 'done', id: 'b', exitCode: 1 });
  assert.ok(
    out.some(
      r => r.type === 'log' && r.stream === 'stderr' && r.line.includes('boom'),
    ),
  );
});

void test('a void return is treated as exitCode 0', async () => {
  const worker: Worker = {
    run: () => Promise.resolve(undefined),
  };
  const out = await collect(worker, ['{"type":"run","id":"c","command":"x"}']);
  assert.deepEqual(out, [{ type: 'done', id: 'c', exitCode: 0 }]);
});

void test('a RunResult with exitCode 0 carries inputs and outputs into done', async () => {
  const worker: Worker = {
    run: () =>
      Promise.resolve({
        exitCode: 0,
        outputs: ['dist/js/index.js'],
      }),
  };
  const out = await collect(worker, ['{"type":"run","id":"a","command":"x"}']);
  assert.deepEqual(out, [
    {
      type: 'done',
      id: 'a',
      exitCode: 0,
      outputs: ['dist/js/index.js'],
    },
  ]);
});

void test('a RunResult that omits exitCode defaults to 0 and forwards inputs/outputs', async () => {
  const worker: Worker = {
    run: () => Promise.resolve({ outputs: [] }),
  };
  const out = await collect(worker, ['{"type":"run","id":"f","command":"x"}']);
  assert.deepEqual(out, [
    {
      type: 'done',
      id: 'f',
      exitCode: 0,
      outputs: [],
    },
  ]);
});

void test('a RunResult with a nonzero exitCode omits inputs and outputs', async () => {
  const worker: Worker = {
    run: () => Promise.resolve({ exitCode: 2, outputs: ['dist'] }),
  };
  const out = await collect(worker, ['{"type":"run","id":"a","command":"x"}']);
  assert.deepEqual(out, [{ type: 'done', id: 'a', exitCode: 2 }]);
});

void test('stdin EOF aborts ctx.signal so cooperative jobs stop, and still emits done', async () => {
  let sawAbort = false;
  const worker: Worker = {
    run: (_req, ctx) =>
      new Promise<number>(resolve => {
        if (ctx.signal.aborted) {
          sawAbort = true;
          resolve(0);
          return;
        }
        ctx.signal.addEventListener('abort', () => {
          sawAbort = true;
          resolve(0);
        });
      }),
  };
  const out = await collect(worker, ['{"type":"run","id":"a","command":"x"}']);
  assert.ok(sawAbort, 'job observed the shutdown abort');
  assert.deepEqual(out.at(-1), { type: 'done', id: 'a', exitCode: 0 });
});

void test('stdin EOF calls shutdown once after in-flight work settles and swallows errors', async () => {
  const events: string[] = [];
  let shutdownCalls = 0;
  const worker: Worker = {
    run: (_req, ctx) =>
      new Promise<number>(resolve => {
        ctx.signal.addEventListener('abort', () => {
          queueMicrotask(() => {
            events.push('job settled');
            resolve(0);
          });
        });
      }),
    shutdown: () => {
      shutdownCalls += 1;
      events.push('shutdown');
      return Promise.reject(new Error('shutdown boom'));
    },
  };

  await collect(worker, ['{"type":"run","id":"a","command":"x"}']);

  assert.equal(shutdownCalls, 1);
  assert.deepEqual(events, ['job settled', 'shutdown']);
});

void test('SIGTERM calls shutdown once after in-flight work settles', async () => {
  const input = new PassThrough();
  const events: string[] = [];
  let shutdownCalls = 0;
  let markJobStarted!: () => void;
  const jobStarted = new Promise<void>(resolve => {
    markJobStarted = resolve;
  });
  const worker: Worker = {
    run: (_req, ctx) =>
      new Promise<number>(resolve => {
        markJobStarted();
        ctx.signal.addEventListener('abort', () => {
          queueMicrotask(() => {
            events.push('job settled');
            resolve(0);
          });
        });
      }),
    shutdown: () => {
      shutdownCalls += 1;
      events.push('shutdown');
    },
  };
  const running = runWorker(worker, {
    input,
    writeLine: () => undefined,
    idleMs: 0,
  });
  input.write('{"type":"run","id":"a","command":"x"}\n');
  await jobStarted;

  process.emit('SIGTERM');
  await running;

  assert.equal(shutdownCalls, 1);
  assert.deepEqual(events, ['job settled', 'shutdown']);
});

void test('a worker with no resolveTask defaults to accept', async () => {
  const worker: Worker = {
    run: () => Promise.resolve(0),
  };
  const out = await collect(worker, [
    '{"type":"resolveTask","id":"z","name":"build","package":"p"}',
  ]);
  assert.deepEqual(out, [
    { type: 'resolved', id: 'z', result: { decision: 'accept' } },
  ]);
});

void test('every run gets a terminal done even with several queued jobs', async () => {
  const worker: Worker = {
    run: () => Promise.resolve(0),
    maxConcurrency: 1,
  };
  const out = await collect(worker, [
    '{"type":"run","id":"a","command":"x"}',
    '{"type":"run","id":"b","command":"x"}',
  ]);
  const dones = out
    .filter(r => r.type === 'done')
    .map(r => (r.type === 'done' ? r.id : ''));
  assert.deepEqual(dones.sort(), ['a', 'b']);
});

// A job that blocks until released, tracking peak concurrency.
const concurrencyHarness = () => {
  let active = 0;
  let peak = 0;
  const gate = (() => {
    let release!: () => void;
    const promise = new Promise<void>(r => {
      release = r;
    });
    return { promise, release };
  })();
  const job = async (): Promise<void> => {
    active += 1;
    peak = Math.max(peak, active);
    await gate.promise;
    active -= 1;
  };
  return { job, gate, peak: () => peak };
};

void test('limiter runs up to max jobs concurrently without memory pressure', async () => {
  const h = concurrencyHarness();
  const limiter = createLimiter(3, {
    overThreshold: () => false,
    wait: () => sleepMs(1),
  });
  const all = Promise.all([
    limiter.run(h.job),
    limiter.run(h.job),
    limiter.run(h.job),
  ]);
  await sleepMs(15);
  assert.equal(h.peak(), 3);
  h.gate.release();
  await all;
});

void test('limiter serializes to one job under heap pressure and GCs on finish', async () => {
  const h = concurrencyHarness();
  let gcCalls = 0;
  const limiter = createLimiter(4, {
    overThreshold: () => true,
    collectGarbage: () => {
      gcCalls += 1;
    },
    wait: () => sleepMs(1),
  });
  const all = Promise.all([
    limiter.run(h.job),
    limiter.run(h.job),
    limiter.run(h.job),
  ]);
  await sleepMs(15);
  // Only one started; the others are held back by the pressure check.
  assert.equal(h.peak(), 1);
  // Releasing lets them run one at a time to completion (progress guaranteed
  // even though we're "over threshold"), GCing on each finish.
  h.gate.release();
  await all;
  assert.equal(gcCalls, 3);
});
