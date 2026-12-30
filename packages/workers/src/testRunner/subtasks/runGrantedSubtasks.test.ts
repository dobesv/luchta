import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import type { RunSubtask, SubtaskSpec } from '../../runtime/protocol.ts';
import type { JobSubtasks } from '../../runtime/worker.ts';
import { createTrace } from '../schedule/createTrace.ts';
import type { QueueTask } from '../schedule/QueueTask.ts';
import { createHeldWeight } from './createHeldWeight.ts';
import type { PlannedSubtask } from './PlannedSubtask.ts';
import { runGrantedSubtasks } from './runGrantedSubtasks.ts';

interface Deferred {
  promise: Promise<string>;
  resolve: (value: string) => void;
  reject: (reason: unknown) => void;
}

const deferred = (): Deferred => {
  let resolve!: (value: string) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<string>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

const tick = (): Promise<void> => new Promise(resolve => setImmediate(resolve));

// A regression can leave `running` pending forever; fail instead of hanging.
const bounded = { timeout: 10_000 };

const fakeSubtasks = (timeline: string[]) => {
  let handler: ((grant: RunSubtask) => void) | undefined;
  let nextGrant = 100;
  const spawned: SubtaskSpec[] = [];
  const subtasks: JobSubtasks = {
    spawn: specs => {
      spawned.push(...specs);
    },
    onGrant: next => {
      handler = next;
    },
    done: ({ key, grant }) => {
      timeline.push(`done:${key}:${grant}`);
    },
  };
  /** Sends a grant and returns its token; pass `token` to resend an old one. */
  const grant = (key: string, weight: number, token?: number): number => {
    const sent = token ?? nextGrant++;
    handler?.({ id: 'pkg#test', key, weight, grant: sent });
    return sent;
  };
  return { subtasks, spawned, grant };
};

const options = (signal = new AbortController().signal) => ({
  packageId: 'example-pkg',
  signal,
  heldWeight: createHeldWeight(),
  trace: createTrace(undefined),
  failed: (task: QueueTask<string>, cause: unknown) =>
    `failed:${task.label}:${cause instanceof Error ? cause.message : ''}`,
  warn: (_message: string) => {},
});

const queueTask = (
  label: string,
  run: () => Promise<string>,
): QueueTask<string> => ({
  kind: 'unit',
  label,
  weight: 1,
  subtaskWeight: 1,
  run,
});

const gatedTask = (
  label: string,
  gate: Deferred,
  timeline: string[],
): QueueTask<string> =>
  queueTask(label, async () => {
    timeline.push(`start:${label}`);
    try {
      return await gate.promise;
    } finally {
      timeline.push(`end:${label}`);
    }
  });

const dones = (timeline: string[]) =>
  timeline.filter(event => event.startsWith('done:'));

test(
  'a batch of 4 granted weight 2 starts at most 2 units at once',
  bounded,
  async () => {
    const timeline: string[] = [];
    const gates = [deferred(), deferred(), deferred(), deferred()];
    const tasks = gates.map((gate, i) => gatedTask(`u${i}`, gate, timeline));
    const { subtasks, grant } = fakeSubtasks(timeline);
    const planned = [{ key: '0', weight: 4, tasks }];
    const running = runGrantedSubtasks(subtasks, planned, options());

    let peak = 0;
    const observe = (): void => {
      const active =
        timeline.filter(e => e.startsWith('start:')).length -
        timeline.filter(e => e.startsWith('end:')).length;
      peak = Math.max(peak, active);
    };

    grant('0', 2);
    await tick();
    observe();
    assert.deepEqual(timeline, ['start:u0', 'start:u1']);
    for (const [i, gate] of gates.entries()) {
      gate.resolve(`ok:u${i}`);
      await tick();
      observe();
    }
    assert.deepEqual(await running, ['ok:u0', 'ok:u1', 'ok:u2', 'ok:u3']);
    assert.equal(peak, 2);
    assert.equal(timeline.filter(e => e.startsWith('start:')).length, 4);
  },
);

test(
  'a failed unit in a batch waits for its siblings before subtaskDone, and every key still runs',
  bounded,
  async () => {
    const timeline: string[] = [];
    const a = deferred();
    const b = deferred();
    const c = deferred();
    const { subtasks, spawned, grant } = fakeSubtasks(timeline);
    const running = runGrantedSubtasks(
      subtasks,
      [
        {
          key: '0',
          weight: 2,
          tasks: [gatedTask('a', a, timeline), gatedTask('b', b, timeline)],
        },
        { key: '1', weight: 1, tasks: [gatedTask('c', c, timeline)] },
      ],
      options(),
    );
    assert.deepEqual(spawned, [
      { key: '0', weight: 2 },
      { key: '1', weight: 1 },
    ]);

    grant('0', 2);
    await tick();
    a.reject(new Error('boom'));
    await tick();
    assert.ok(!timeline.includes('done:0:100'), 'done must wait for b');
    b.resolve('ok:b');
    await tick();
    assert.ok(timeline.indexOf('end:b') < timeline.indexOf('done:0:100'));

    grant('1', 1);
    c.resolve('ok:c');
    assert.deepEqual(await running, ['failed:a:boom', 'ok:b', 'ok:c']);
    assert.deepEqual(dones(timeline), ['done:0:100', 'done:1:101']);
  },
);

test(
  'a repeat of a running grant is ignored, and every other stray grant is echoed at once',
  bounded,
  async () => {
    const timeline: string[] = [];
    const gate = deferred();
    const { subtasks, grant } = fakeSubtasks(timeline);
    const warnings: string[] = [];
    const running = runGrantedSubtasks(
      subtasks,
      [{ key: '0', weight: 1, tasks: [gatedTask('a', gate, timeline)] }],
      { ...options(), warn: message => warnings.push(message) },
    );
    const first = grant('0', 1);
    try {
      grant('0', 1, first);
      // Echoing the repeat would release the weight unit a still uses.
      assert.deepEqual(dones(timeline), []);
      grant('0', 1);
      grant('9', 1);
      assert.deepEqual(dones(timeline), ['done:0:101', 'done:9:102']);
    } finally {
      gate.resolve('ok:a');
    }
    assert.deepEqual(await running, ['ok:a']);
    assert.equal(timeline.filter(e => e === 'start:a').length, 1);
    assert.deepEqual(dones(timeline), [
      'done:0:101',
      'done:9:102',
      'done:0:100',
    ]);
    grant('0', 1, first);
    assert.equal(timeline.filter(e => e === 'done:0:100').length, 2);
    assert.deepEqual(warnings, [
      'Ignoring repeated subtask grant 0 (grant 100)',
      'Returning unexpected subtask grant 0 (grant 101)',
      'Returning unexpected subtask grant 9 (grant 102)',
      'Returning unexpected subtask grant 0 (grant 100)',
    ]);
  },
);

test(
  'a grant for a key shutdown already failed is echoed',
  bounded,
  async () => {
    const timeline: string[] = [];
    const controller = new AbortController();
    const { subtasks, grant } = fakeSubtasks(timeline);
    const running = runGrantedSubtasks(
      subtasks,
      [{ key: '0', weight: 1, tasks: [gatedTask('a', deferred(), timeline)] }],
      options(controller.signal),
    );
    controller.abort();
    grant('0', 1);
    assert.deepEqual(await running, [
      'failed:a:The worker shut down before the file ran',
    ]);
    assert.deepEqual(timeline, ['done:0:100']);
  },
);

test(
  'the held weight is the sum of the grants of the keys still running',
  bounded,
  async () => {
    const timeline: string[] = [];
    const a = deferred();
    const b = deferred();
    const { subtasks, grant } = fakeSubtasks(timeline);
    const settings = options();
    const { heldWeight } = settings;
    const running = runGrantedSubtasks(
      subtasks,
      [
        { key: '0', weight: 3, tasks: [gatedTask('a', a, timeline)] },
        { key: '1', weight: 2, tasks: [gatedTask('b', b, timeline)] },
      ],
      settings,
    );
    try {
      assert.equal(heldWeight.held(), 0);
      grant('0', 3);
      await tick();
      assert.equal(heldWeight.held(), 3);
      grant('1', 2);
      await tick();
      assert.equal(heldWeight.held(), 5);
      a.resolve('ok:a');
      await tick();
      assert.equal(heldWeight.held(), 2);
    } finally {
      a.resolve('ok:a');
      b.resolve('ok:b');
    }
    assert.deepEqual(await running, ['ok:a', 'ok:b']);
    assert.equal(heldWeight.held(), 0);
  },
);

test('the held weight comes back when a unit throws', bounded, async () => {
  const timeline: string[] = [];
  const a = deferred();
  const { subtasks, grant } = fakeSubtasks(timeline);
  const settings = options();
  const running = runGrantedSubtasks(
    subtasks,
    [
      {
        key: '0',
        weight: 2,
        tasks: [
          gatedTask('a', a, timeline),
          queueTask('sync-throw', () => {
            throw new Error('thrown');
          }),
        ],
      },
    ],
    settings,
  );
  try {
    grant('0', 2);
    await tick();
    assert.equal(settings.heldWeight.held(), 2);
  } finally {
    a.reject(new Error('boom'));
  }
  assert.deepEqual(await running, [
    'failed:a:boom',
    'failed:sync-throw:thrown',
  ]);
  assert.equal(settings.heldWeight.held(), 0);
  assert.deepEqual(dones(timeline), ['done:0:100']);
});

test(
  'a failed callback that throws rejects only after every grant is echoed',
  bounded,
  async () => {
    const timeline: string[] = [];
    const gate = deferred();
    const { subtasks, grant } = fakeSubtasks(timeline);
    const running = runGrantedSubtasks(
      subtasks,
      [
        {
          key: '0',
          weight: 1,
          tasks: [queueTask('a', () => Promise.reject(new Error('boom')))],
        },
        { key: '1', weight: 1, tasks: [gatedTask('b', gate, timeline)] },
      ],
      {
        ...options(),
        failed: () => {
          throw new Error('cannot report');
        },
      },
    );
    let settled = false;
    const rejected = assert.rejects(running, /cannot report/).then(() => {
      settled = true;
    });
    grant('0', 1);
    grant('1', 1);
    await tick();
    assert.equal(settled, false, 'must wait for the other key');
    gate.resolve('ok:b');
    await rejected;
    assert.deepEqual(dones(timeline), ['done:0:100', 'done:1:101']);
  },
);

test('shutdown fails keys that were never granted', bounded, async () => {
  const timeline: string[] = [];
  const gate = deferred();
  const controller = new AbortController();
  const { subtasks, grant } = fakeSubtasks(timeline);
  const running = runGrantedSubtasks(
    subtasks,
    [
      { key: '0', weight: 1, tasks: [gatedTask('a', gate, timeline)] },
      { key: '1', weight: 1, tasks: [gatedTask('b', deferred(), timeline)] },
    ],
    options(controller.signal),
  );
  grant('0', 1);
  controller.abort();
  gate.resolve('ok:a');
  assert.deepEqual(await running, [
    'ok:a',
    'failed:b:The worker shut down before the file ran',
  ]);
  assert.ok(!timeline.includes('start:b'));
});

test(
  'a signal already aborted fails every key without waiting',
  bounded,
  async () => {
    const { subtasks } = fakeSubtasks([]);
    const results = await runGrantedSubtasks(
      subtasks,
      [{ key: '0', weight: 1, tasks: [gatedTask('a', deferred(), [])] }],
      options(AbortSignal.abort()),
    );
    assert.deepEqual(results, [
      'failed:a:The worker shut down before the file ran',
    ]);
  },
);

test(
  'shutdown fails the unstarted units of a granted key without running them',
  bounded,
  async () => {
    const timeline: string[] = [];
    const controller = new AbortController();
    const gates = [deferred(), deferred(), deferred(), deferred()];
    const tasks = gates.map((gate, i) => gatedTask(`u${i}`, gate, timeline));
    const { subtasks, grant } = fakeSubtasks(timeline);
    const settings = options(controller.signal);
    const running = runGrantedSubtasks(
      subtasks,
      [{ key: '0', weight: 4, tasks }],
      settings,
    );
    grant('0', 2);
    await tick();
    controller.abort();
    for (const [i, gate] of gates.entries()) {
      gate.resolve(`ok:u${i}`);
    }
    assert.deepEqual(await running, [
      'ok:u0',
      'ok:u1',
      'failed:u2:The worker shut down before the file ran',
      'failed:u3:The worker shut down before the file ran',
    ]);
    assert.deepEqual(
      timeline.filter(e => e.startsWith('start:')),
      ['start:u0', 'start:u1'],
    );
    assert.deepEqual(dones(timeline), ['done:0:100']);
    assert.equal(settings.heldWeight.held(), 0);
  },
);

test('a weight-0 grant holds no weight and still runs', bounded, async () => {
  const timeline: string[] = [];
  const gate = deferred();
  const { subtasks, grant } = fakeSubtasks(timeline);
  const capacities: number[] = [];
  const settings = {
    ...options(),
    trace: (_unit: object, event: { capacity: number }) => {
      capacities.push(event.capacity);
    },
  };
  const running = runGrantedSubtasks(
    subtasks,
    [{ key: '0', weight: 1, tasks: [gatedTask('a', gate, timeline)] }],
    settings,
  );
  grant('0', 0);
  await tick();
  assert.equal(settings.heldWeight.held(), 0);
  gate.resolve('ok:a');
  assert.deepEqual(await running, ['ok:a']);
  assert.deepEqual(capacities, [0, 0, 0]);
});

test(
  'a spawn that throws leaves no abort listener behind',
  bounded,
  async () => {
    const controller = new AbortController();
    const { subtasks } = fakeSubtasks([]);
    let failures = 0;
    const running = runGrantedSubtasks(
      {
        ...subtasks,
        spawn: () => {
          throw new Error('Duplicate subtask key');
        },
      },
      [{ key: '0', weight: 1, tasks: [gatedTask('a', deferred(), [])] }],
      {
        ...options(controller.signal),
        failed: () => {
          failures += 1;
          return 'failed';
        },
      },
    );
    await assert.rejects(running, /Duplicate subtask key/);
    assert.equal(getEventListeners(controller.signal, 'abort').length, 0);
    controller.abort();
    await tick();
    assert.equal(failures, 0);
  },
);

test('an empty plan resolves without spawning', bounded, async () => {
  const { subtasks, spawned } = fakeSubtasks([]);
  const planned: PlannedSubtask<QueueTask<string>>[] = [];
  assert.deepEqual(await runGrantedSubtasks(subtasks, planned, options()), []);
  assert.deepEqual(spawned, []);
});

test(
  'the trace records eligible, started and finished for each granted unit',
  bounded,
  async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'subtask-trace-'));
    const tracePath = path.join(directory, 'trace.jsonl');
    const timeline: string[] = [];
    const a = deferred();
    const b = deferred();
    try {
      const { subtasks, grant } = fakeSubtasks(timeline);
      const running = runGrantedSubtasks(
        subtasks,
        [
          {
            key: 'k',
            weight: 2,
            tasks: [gatedTask('a', a, timeline), gatedTask('b', b, timeline)],
          },
        ],
        { ...options(), trace: createTrace(tracePath) },
      );
      grant('k', 2);
      await tick();
      a.resolve('ok:a');
      await tick();
      b.resolve('ok:b');
      assert.deepEqual(await running, ['ok:a', 'ok:b']);

      const events = readFileSync(tracePath, 'utf8')
        .trim()
        .split('\n')
        .map(line => JSON.parse(line) as Record<string, unknown>);
      // capacity is the granted weight and scope is the granted subtask.
      const shared = {
        mode: 'subtask',
        package: 'example-pkg',
        scope: `${process.pid}:example-pkg#k`,
        kind: 'unit',
        weight: 1,
        capacity: 2,
        key: 'k',
      };
      assert.deepEqual(
        events.map(({ t, unit, ...rest }) => {
          assert.equal(typeof t, 'number');
          assert.equal(typeof unit, 'string');
          return rest;
        }),
        [
          { ev: 'unit_eligible', ...shared, file: 'a' },
          { ev: 'unit_eligible', ...shared, file: 'b' },
          { ev: 'unit_started', ...shared, file: 'a' },
          { ev: 'unit_started', ...shared, file: 'b' },
          { ev: 'unit_finished', ...shared, file: 'a' },
          { ev: 'unit_finished', ...shared, file: 'b' },
        ],
      );
      const ids = events.map(event => event.unit);
      assert.equal(new Set(ids).size, 2);
      assert.deepEqual(ids, [ids[0], ids[1], ids[0], ids[1], ids[0], ids[1]]);
    } finally {
      a.resolve('');
      b.resolve('');
      rmSync(directory, { recursive: true, force: true });
    }
  },
);

test('the trace has the weight a unit is charged, not what it asked for', bounded, async () => {
  const { subtasks, grant } = fakeSubtasks([]);
  const weights: number[] = [];
  const task = { ...queueTask('heavy', async () => 'ok'), subtaskWeight: 5 };
  const running = runGrantedSubtasks(
    subtasks,
    [{ key: '0', weight: 5, tasks: [task] }],
    { ...options(), trace: (_unit, { weight }) => void weights.push(weight) },
  );
  grant('0', 2);
  await running;
  assert.deepEqual(weights, [2, 2, 2]);
});

test('a grant after a spawn that threw runs nothing', bounded, async () => {
  const timeline: string[] = [];
  const { subtasks, grant } = fakeSubtasks(timeline);
  const task = queueTask('a', async () => {
    timeline.push('ran');
    return 'ok';
  });
  await assert.rejects(
    runGrantedSubtasks(
      {
        ...subtasks,
        spawn: () => {
          throw new Error('no pipe');
        },
      },
      [{ key: '0', weight: 1, tasks: [task] }],
      options(),
    ),
    /no pipe/,
  );
  const token = grant('0', 1);
  await tick();
  assert.deepEqual(timeline, [`done:0:${token}`]);
});
