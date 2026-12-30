import assert from 'node:assert/strict';
import { test } from 'node:test';
import driveSubtaskWorker from '../../runtime/testing/driveSubtaskWorker.ts';
import type { Worker } from '../../runtime/worker.ts';
import { createHeldWeight } from '../subtasks/createHeldWeight.ts';
import { planSubtasks } from '../subtasks/planSubtasks.ts';
import { runGrantedSubtasks } from '../subtasks/runGrantedSubtasks.ts';
import type { PackageSlots } from '../types.ts';
import { createPackageSlots, withPackageSlot } from './createPackageSlots.ts';
import { createTrace } from './createTrace.ts';

const bounded = { timeout: 10_000 };

const runLine = (id: string, offer: { subtasks?: number }): string =>
  JSON.stringify({
    type: 'run',
    id,
    command: 'run-tests',
    cwd: '/repo/pkg',
    ...offer,
  });

const ids = ['a', 'b', 'c'];

// Holds the first package open until `release`, as its last file would.
const slottedWorker = (timeline: string[], limit: number) => {
  let release!: () => void;
  const firstMayFinish = new Promise<void>(resolve => {
    release = resolve;
  });
  const slots = createPackageSlots(limit);
  const worker: Worker = {
    run: (req, ctx) =>
      withPackageSlot(ctx, slots, ctx.subtasks, async () => {
        timeline.push(`open:${req.id}`);
        if (req.id === 'a') {
          await firstMayFinish;
        }
        timeline.push(`close:${req.id}`);
        return 0;
      }),
  };
  return { worker, release };
};

test('one slot runs two packages one after the other', bounded, async () => {
  const slots = createPackageSlots(1);
  const job = { signal: new AbortController().signal };
  const timeline: string[] = [];
  const open = (name: string) =>
    withPackageSlot(job, slots, undefined, async () => {
      timeline.push(`open:${name}`);
      await new Promise(resolve => setImmediate(resolve));
      timeline.push(`close:${name}`);
      return name;
    });
  assert.deepEqual(await Promise.all([open('a'), open('b')]), ['a', 'b']);
  assert.deepEqual(timeline, ['open:a', 'close:a', 'open:b', 'close:b']);
});

test(
  'a weight-0 subtask is spawned and its grant echoed before the slot is taken',
  bounded,
  async () => {
    const timeline: string[] = [];
    const slots: PackageSlots = {
      run: fn => {
        timeline.push('slot');
        return fn();
      },
    };
    const worker: Worker = {
      run: (_req, ctx) =>
        withPackageSlot(ctx, slots, ctx.subtasks, async () => 0),
    };
    await driveSubtaskWorker(worker, [runLine('a', { subtasks: 1 })], {
      onFrame: frame => {
        timeline.push(
          frame.type === 'spawnSubtasks'
            ? `spawn:${frame.subtasks.map(subtask => subtask.weight)}`
            : frame.type,
        );
      },
    });
    assert.deepEqual(timeline, ['spawn:0', 'subtaskDone', 'slot', 'done']);
  },
);

test(
  'packages waiting for a slot give up their weight before any slot frees',
  bounded,
  async () => {
    const timeline: string[] = [];
    const { worker, release } = slottedWorker(timeline, 1);
    let yielded = 0;
    await driveSubtaskWorker(
      worker,
      ids.map(id => runLine(id, { subtasks: 1 })),
      {
        onFrame: frame => {
          if (frame.type === 'subtaskDone') {
            yielded += 1;
            // Would never be reached if a waiting package kept its weight until
            // the open one finished.
            if (yielded === ids.length) {
              release();
            }
          }
        },
      },
    );
    assert.deepEqual(timeline, [
      'open:a',
      'close:a',
      'open:b',
      'close:b',
      'open:c',
      'close:c',
    ]);
  },
);

test(
  'caps open packages without an offer and announces nothing',
  bounded,
  async () => {
    const timeline: string[] = [];
    const { worker, release } = slottedWorker(timeline, 2);
    const frames = await driveSubtaskWorker(
      worker,
      ids.map(id => runLine(id, {})),
      {
        onFrame: frame => {
          // b and c take turns in the second slot while a holds the first.
          if (frame.type === 'done' && frame.id === 'c') {
            release();
          }
        },
      },
    );
    assert.deepEqual(timeline, [
      'open:a',
      'open:b',
      'close:b',
      'open:c',
      'close:c',
      'close:a',
    ]);
    assert.ok(frames.every(frame => frame.type === 'done'));
  },
);

test(
  'an open package runs its files only once Luchta grants their weight',
  bounded,
  async () => {
    const timeline: string[] = [];
    const slots = createPackageSlots(1);
    const unit = {
      kind: 'browser',
      weight: 4,
      subtaskWeight: 4,
      run: async () => {
        timeline.push('run');
        return true;
      },
    };
    const worker: Worker = {
      run: async (_req, ctx) => {
        const subtasks = ctx.subtasks!;
        const results = await withPackageSlot(ctx, slots, subtasks, () =>
          runGrantedSubtasks(subtasks, planSubtasks([unit], 1), {
            packageId: 'pkg',
            signal: ctx.signal,
            heldWeight: createHeldWeight(),
            trace: createTrace(undefined),
            failed: () => false,
            warn: () => {},
          }),
        );
        return results.every(Boolean) ? 0 : 1;
      },
    };
    const frames = await driveSubtaskWorker(
      worker,
      [runLine('a', { subtasks: 1 })],
      {
        holdGrant: key => key === '0',
        onFrame: (frame, releaseHeld) => {
          if (frame.type === 'spawnSubtasks') {
            timeline.push(`announce:${frame.subtasks[0]?.weight}`);
            if (frame.subtasks[0]?.key === '0') {
              setTimeout(() => {
                timeline.push('grant');
                releaseHeld();
              }, 10);
            }
          }
        },
      },
    );
    assert.deepEqual(timeline, ['announce:0', 'announce:4', 'grant', 'run']);
    assert.deepEqual(frames.at(-1), { type: 'done', id: 'a', exitCode: 0 });
  },
);

test('a package that fails frees its slot', bounded, async () => {
  const slots = createPackageSlots(1);
  const job = { signal: new AbortController().signal };
  await assert.rejects(
    withPackageSlot(job, slots, undefined, () =>
      Promise.reject(new Error('boom')),
    ),
    /boom/,
  );
  assert.equal(
    await withPackageSlot(job, slots, undefined, async () => 'ran'),
    'ran',
  );
});

test('a waiter does not open after shutdown', bounded, async () => {
  const slots = createPackageSlots(1);
  const shutdown = new AbortController();
  let release!: () => void;
  const held = new Promise<void>(resolve => {
    release = resolve;
  });
  const open = withPackageSlot(
    { signal: new AbortController().signal },
    slots,
    undefined,
    () => held,
  );
  let opened = false;
  const waiter = withPackageSlot(
    { signal: shutdown.signal },
    slots,
    undefined,
    async () => {
      opened = true;
    },
  );
  shutdown.abort();
  release();
  await open;
  await assert.rejects(waiter, { name: 'AbortError' });
  assert.equal(opened, false);
});

test('a limit that is not a positive integer is refused', () => {
  for (const limit of [0, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.throws(() => createPackageSlots(limit), {
      name: 'RangeError',
      message: `limit must be a positive integer, got ${limit}`,
    });
  }
});

test('a callback that throws frees its slot', bounded, async () => {
  const slots = createPackageSlots(1);
  await assert.rejects(
    slots.run(() => {
      throw new Error('boom');
    }),
    /boom/,
  );
  assert.equal(await slots.run(async () => 'ran'), 'ran');
});
