import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { test } from 'node:test';
import type { RunSubtask, SubtaskSpec } from '../../runtime/protocol.ts';
import type { JobSubtasks } from '../../runtime/worker.ts';
import { yieldTaskWeight } from './yieldTaskWeight.ts';

const bounded = { timeout: 10_000 };

const fakeSubtasks = () => {
  const spawned: SubtaskSpec[] = [];
  const done: RunSubtask[] = [];
  let handler: ((grant: RunSubtask) => void) | undefined;
  const subtasks: JobSubtasks = {
    spawn: specs => {
      spawned.push(...specs);
    },
    onGrant: next => {
      handler = next;
    },
    done: grant => {
      done.push(grant);
    },
  };
  return {
    subtasks,
    spawned,
    done,
    grant: (grant: RunSubtask) => handler?.(grant),
  };
};

test(
  'announces one weight-0 subtask and settles its grant',
  bounded,
  async () => {
    const { subtasks, spawned, done, grant } = fakeSubtasks();
    const yielded = yieldTaskWeight(subtasks, new AbortController().signal);

    assert.deepEqual(
      spawned.map(spec => spec.weight),
      [0],
    );
    // Must not collide with the planner's numeric keys.
    assert.ok(Number.isNaN(Number(spawned[0]!.key)));
    const sent = { id: 'pkg#test', key: spawned[0]!.key, weight: 0, grant: 7 };
    grant(sent);
    await yielded;
    assert.deepEqual(done, [sent]);
  },
);

test('rejects when the worker shuts down first', bounded, async () => {
  const { subtasks, done } = fakeSubtasks();
  const shutdown = new AbortController();
  const yielded = yieldTaskWeight(subtasks, shutdown.signal);
  shutdown.abort();

  await assert.rejects(yielded, { name: 'AbortError' });
  assert.deepEqual(done, []);
});

test(
  'rejects without announcing when the worker is already shutting down',
  bounded,
  async () => {
    const { subtasks, spawned } = fakeSubtasks();
    await assert.rejects(yieldTaskWeight(subtasks, AbortSignal.abort()), {
      name: 'AbortError',
    });
    assert.deepEqual(spawned, []);
  },
);

test('a spawn that throws leaves no abort listener behind', bounded, async () => {
  const { subtasks } = fakeSubtasks();
  const shutdown = new AbortController();
  const yielded = yieldTaskWeight(
    {
      ...subtasks,
      spawn: () => {
        throw new Error('Duplicate subtask key');
      },
    },
    shutdown.signal,
  );

  await assert.rejects(yielded, /Duplicate subtask key/);
  assert.equal(getEventListeners(shutdown.signal, 'abort').length, 0);
});

test('returns the grant of another key and goes on waiting', bounded, async () => {
  const { subtasks, spawned, done, grant } = fakeSubtasks();
  let resolved = false;
  const yielded = yieldTaskWeight(subtasks, new AbortController().signal).then(() => {
    resolved = true;
  });
  const other = { id: 'pkg#test', key: '0', weight: 1, grant: 7 };
  grant(other);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(resolved, false);
  const own = { id: 'pkg#test', key: spawned[0]!.key, weight: 0, grant: 8 };
  grant(own);
  await yielded;
  assert.deepEqual(done, [other, own]);
});
