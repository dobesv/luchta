import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { test } from 'node:test';
import { createScheduler } from './createScheduler.ts';
import type { TraceEvent } from './createTrace.ts';
import type { QueueTask } from './QueueTask.ts';

const wait = (milliseconds: number): Promise<void> =>
  new Promise(resolve => setTimeout(resolve, milliseconds));

const turn = (): Promise<void> => new Promise(resolve => setImmediate(resolve));

const createGate = () => {
  let open!: () => void;
  const opened = new Promise<void>(resolve => {
    open = resolve;
  });
  return { open, opened };
};

const task = <Result>(
  weight: number,
  run: () => Promise<Result>,
  label?: string,
): QueueTask<Result> => ({
  kind: 'unit',
  weight,
  subtaskWeight: 1,
  label,
  run,
});

const options = <Result = void>(signal = new AbortController().signal) => ({
  signal,
  failed: (_task: QueueTask<Result>, cause: unknown): Result => {
    throw cause;
  },
});

const scheduler = (concurrency: number) =>
  createScheduler({ concurrency, trace: () => {} });

test('keeps total in-flight weight within the capacity', async () => {
  const queue = scheduler(6);
  let inFlightWeight = 0;
  let maxInFlightWeight = 0;
  const weights = [4, 2, 5, 3, 1, 2, 1, 1];
  const makeTasks = (count: number) =>
    Array.from({ length: count }, (_, index) => {
      const weight = weights[index % weights.length]!;
      return task(weight, async () => {
        inFlightWeight += weight;
        maxInFlightWeight = Math.max(maxInFlightWeight, inFlightWeight);
        await wait(2);
        inFlightWeight -= weight;
      });
    });

  await Promise.all(
    ['package-a', 'package-b', 'package-c'].flatMap(id =>
      queue.enqueue(id, makeTasks(20), options()),
    ),
  );

  assert.equal(maxInFlightWeight, 6);
  assert.equal(inFlightWeight, 0);
});

test('results come back in the order the tasks were given', async () => {
  const results = scheduler(2).enqueue(
    'package',
    [
      task(1, async () => wait(5).then(() => 'slow')),
      task(1, async () => 'quick'),
    ],
    options<string>(),
  );
  assert.deepEqual(await Promise.all(results), ['slow', 'quick']);
  assert.deepEqual(scheduler(2).enqueue('package', [], options()), []);
});

test('starts a small package before a large package drains', async () => {
  const queue = scheduler(1);
  let largeStarted = 0;
  const smallStartPositions: number[] = [];
  const largeTasks = Array.from({ length: 10 }, () =>
    task(1, async () => {
      largeStarted += 1;
      await wait(2);
    }),
  );
  const smallTasks = Array.from({ length: 3 }, () =>
    task(1, async () => {
      smallStartPositions.push(largeStarted);
      await wait(2);
    }),
  );

  await Promise.all([
    ...queue.enqueue('large-package', largeTasks, options()),
    ...queue.enqueue('small-package', smallTasks, options()),
  ]);

  // The large task that was already running, one more, then turns are taken.
  assert.deepEqual(smallStartPositions, [2, 3, 4]);
});

test('fills spare capacity behind a file that is too heavy to start', async () => {
  const queue = scheduler(4);
  const blockers = createGate();
  const blocking = queue.enqueue(
    'blocking-package',
    Array.from({ length: 3 }, () => task(1, () => blockers.opened)),
    options(),
  );
  const started: string[] = [];
  const mixed = queue.enqueue(
    'mixed-package',
    [
      task(4, async () => {
        started.push('heavy');
      }),
      task(1, async () => {
        started.push('light');
      }),
    ],
    options(),
  );
  try {
    await turn();
    assert.deepEqual(started, ['light']);
  } finally {
    blockers.open();
    await Promise.all([...blocking, ...mixed]);
  }
  assert.deepEqual(started, ['light', 'heavy']);
});

test('a task heavier than the queue runs, alone', async () => {
  const queue = scheduler(4);
  const gate = createGate();
  const started: string[] = [];
  const tracked = (label: string, weight: number) =>
    task(weight, async () => {
      started.push(label);
      if (label === 'heavy') {
        await gate.opened;
      }
    });

  const first = queue.enqueue(
    'package',
    [tracked('heavy', 10), tracked('behind', 1)],
    options(),
  );
  await turn();
  const later = queue.enqueue('other-package', [tracked('later', 1)], options());
  try {
    await turn();
    assert.deepEqual(started, ['heavy']);
  } finally {
    gate.open();
    await Promise.all([...first, ...later]);
  }
  assert.deepEqual([...started].sort(), ['behind', 'heavy', 'later']);
});

test('a task that fails settles through failed, and the rest still run', async () => {
  const causes: [string | undefined, string][] = [];
  const results = scheduler(1).enqueue(
    'package',
    [
      task(
        1,
        async (): Promise<string> => {
          throw new Error('boom');
        },
        'a.test.ts',
      ),
      task(1, async () => 'passed', 'b.test.ts'),
    ],
    {
      signal: new AbortController().signal,
      failed: (failedTask, cause) => {
        causes.push([failedTask.label, (cause as Error).message]);
        return 'failed';
      },
    },
  );

  assert.deepEqual(await Promise.all(results), ['failed', 'passed']);
  assert.deepEqual(causes, [['a.test.ts', 'boom']]);
});

test('rejects when failed itself throws, and frees the capacity', async () => {
  const queue = scheduler(1);
  const [broken] = queue.enqueue(
    'package',
    [
      task(1, async () => {
        throw new Error('boom');
      }),
    ],
    options(),
  );
  await assert.rejects(broken!, /boom/);
  await Promise.all(queue.enqueue('package', [task(1, async () => {})], options()));
});

test('aborting fails the queued tasks and lets the running ones finish', async () => {
  const queue = scheduler(1);
  const controller = new AbortController();
  const gate = createGate();
  const ran: string[] = [];
  const run = (label: string) =>
    task(
      1,
      async () => {
        ran.push(label);
        await gate.opened;
        return 'passed';
      },
      label,
    );
  const failed = (_task: QueueTask<string>, cause: unknown): string => {
    assert.match((cause as Error).message, /shut down before/);
    return 'not run';
  };

  const aborted = queue.enqueue('package', [run('a'), run('b'), run('c')], {
    signal: controller.signal,
    failed,
  });
  const other = queue.enqueue('other-package', [run('d')], {
    signal: new AbortController().signal,
    failed,
  });
  controller.abort();

  assert.deepEqual(await Promise.all(aborted.slice(1)), ['not run', 'not run']);
  gate.open();
  assert.deepEqual(await Promise.all([aborted[0], ...other]), [
    'passed',
    'passed',
  ]);
  assert.deepEqual(ran, ['a', 'd']);
});

test('aborting a shared signal fails the queued tasks of every package', async () => {
  const queue = scheduler(1);
  const controller = new AbortController();
  const gate = createGate();
  const ran: string[] = [];
  const failedLabels: (string | undefined)[] = [];
  const run = (label: string) =>
    task(
      1,
      async () => {
        ran.push(label);
        await gate.opened;
        return 'passed';
      },
      label,
    );
  const shared = {
    signal: controller.signal,
    failed: (failedTask: QueueTask<string>): string => {
      failedLabels.push(failedTask.label);
      return 'not run';
    },
  };

  const results = [
    ...queue.enqueue('package', [run('a'), run('b')], shared),
    ...queue.enqueue('other-package', [run('c'), run('d')], shared),
  ];
  controller.abort();
  gate.open();

  assert.deepEqual(await Promise.all(results), [
    'passed',
    'not run',
    'not run',
    'not run',
  ]);
  assert.deepEqual(ran, ['a']);
  assert.deepEqual(failedLabels, ['b', 'c', 'd']);
});

test('tasks enqueued after the abort are failed without running', async () => {
  const queue = scheduler(1);
  let ran = false;
  const results = queue.enqueue(
    'package',
    [
      task(1, async () => {
        ran = true;
        return 'passed';
      }),
    ],
    { signal: AbortSignal.abort(), failed: () => 'not run' },
  );
  assert.deepEqual(await Promise.all(results), ['not run']);
  assert.equal(ran, false);
});

test('stops listening to the signal once every task has started', async () => {
  const { signal } = new AbortController();
  const results = scheduler(1).enqueue(
    'package',
    [task(1, async () => {}), task(1, async () => {})],
    options(signal),
  );
  assert.equal(getEventListeners(signal, 'abort').length, 1);
  await Promise.all(results);
  assert.equal(getEventListeners(signal, 'abort').length, 0);
});

test('two schedulers do not share capacity', async () => {
  const gate = createGate();
  let running = 0;
  const tasks = () =>
    Array.from({ length: 3 }, () =>
      task(1, async () => {
        running += 1;
        await gate.opened;
      }),
    );
  const results = [scheduler(2), scheduler(2)].flatMap(queue =>
    queue.enqueue('package', tasks(), options()),
  );
  await turn();
  assert.equal(running, 4);
  gate.open();
  await Promise.all(results);
});

test('traces eligible, started and finished for each unit', async () => {
  const events: { unit: object; event: TraceEvent }[] = [];
  const queue = createScheduler({
    concurrency: 4,
    trace: (unit, event) => events.push({ unit, event }),
  });
  assert.equal(queue.concurrency, 4);
  const gate = createGate();
  const running = queue.enqueue(
    'trace-package',
    [
      task(1, () => gate.opened, 'a.test.ts'),
      task(9, () => gate.opened, 'b.test.ts'),
    ],
    options(),
  );
  gate.open();
  await Promise.all(running);

  const shared = { mode: 'local', package: 'trace-package', capacity: 4 };
  const a = { ...shared, file: 'a.test.ts', kind: 'unit', weight: 1 };
  // The weight traced is the weight held, not the weight asked for.
  const b = { ...shared, file: 'b.test.ts', kind: 'unit', weight: 4 };
  assert.deepEqual(
    events.map(({ event }) => event),
    [
      { event: 'eligible', ...a, inFlightWeight: 0 },
      { event: 'eligible', ...b, inFlightWeight: 0 },
      { event: 'started', ...a, inFlightWeight: 1 },
      { event: 'finished', ...a, inFlightWeight: 0 },
      { event: 'started', ...b, inFlightWeight: 4 },
      { event: 'finished', ...b, inFlightWeight: 0 },
    ],
  );
  // One object per unit, kept across its three events.
  const [first, second] = events.map(({ unit }) => unit);
  assert.notEqual(first, second);
  assert.deepEqual(
    events.map(({ unit }) => (unit === first ? 'a' : 'b')),
    ['a', 'b', 'a', 'a', 'b', 'b'],
  );
});
