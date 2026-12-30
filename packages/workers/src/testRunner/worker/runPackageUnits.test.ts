import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { RunSubtask } from '../../runtime/protocol.ts';
import driveSubtaskWorker from '../../runtime/testing/driveSubtaskWorker.ts';
import {
  bounded,
  deferred,
  fakeJob,
  fakeRunner,
  fileResult,
  testPackage,
  testRequest,
  testUnit,
  waitUntil,
} from '../testing/workerHarness.ts';
import type { FileResult, TestUnit } from '../types.ts';
import { createTestRunnerWorker } from './createTestRunnerWorker.ts';
import type { TestRunnerWorkerOptions } from './workerSettings.ts';

const workerFor = (
  units: readonly TestUnit[],
  options: Partial<TestRunnerWorkerOptions> = {},
) =>
  createTestRunnerWorker({
    runners: [fakeRunner('fake', units)],
    concurrency: 4,
    env: {},
    ...options,
  });

const runLine = (cwd: string, offer = true): string =>
  JSON.stringify({
    type: 'run',
    ...testRequest(cwd),
    ...(offer ? { subtasks: 1 } : {}),
  });

const timedUnit = (
  timeline: string[],
  file: string,
  outcome: () => Promise<FileResult>,
): TestUnit =>
  testUnit(file, {
    run: async () => {
      timeline.push(`start:${file}`);
      try {
        return await outcome();
      } finally {
        timeline.push(`end:${file}`);
      }
    },
  });

test(
  'a failed unit in a batch: subtaskDone waits for its sibling and every key runs before done(1)',
  bounded,
  async t => {
    const cwd = await testPackage(t, 'fake');
    const timeline: string[] = [];
    const worker = workerFor(
      [
        timedUnit(timeline, 'a.test.ts', () => Promise.reject(new Error('boom'))),
        timedUnit(timeline, 'b.test.ts', async () => {
          await new Promise(resolve => setTimeout(resolve, 20));
          return fileResult('b.test.ts');
        }),
        timedUnit(timeline, 'c.test.ts', async () => fileResult('c.test.ts')),
      ],
      { subtaskBatch: 2 },
    );
    const frames = await driveSubtaskWorker(worker, [runLine(cwd)], {
      onFrame: frame => {
        if (frame.type === 'subtaskDone') {
          timeline.push(`subtaskDone:${frame.key}`);
        } else if (frame.type === 'done') {
          timeline.push(`done:${frame.exitCode}`);
        }
      },
    });
    assert.deepEqual(
      frames.find(frame => frame.type === 'spawnSubtasks'),
      {
        type: 'spawnSubtasks',
        id: 'pkg#test',
        version: 1,
        subtasks: [
          { key: '0', weight: 2 },
          { key: '1', weight: 1 },
        ],
      },
    );
    assert.ok(
      timeline.indexOf('end:b.test.ts') < timeline.indexOf('subtaskDone:0'),
    );
    for (const file of ['a.test.ts', 'b.test.ts', 'c.test.ts']) {
      assert.ok(timeline.includes(`end:${file}`), file);
    }
    assert.equal(timeline.at(-1), 'done:1');
    assert.deepEqual(
      timeline.filter(event => /^(subtaskDone|done)/.test(event)).sort(),
      ['done:1', 'subtaskDone:0', 'subtaskDone:1'],
    );
  },
);

test(
  'a failing unit reports its grant while another is held, and done(1) waits for every grant',
  bounded,
  async t => {
    const cwd = await testPackage(t, 'fake');
    const timeline: string[] = [];
    const bGate = deferred();
    const worker = workerFor([
      // Fails as soon as it is granted.
      timedUnit(timeline, 'a.test.ts', async () => fileResult('a', false)),
      // Granted and still running when a fails.
      timedUnit(timeline, 'b.test.ts', async () => {
        await bGate.promise;
        return fileResult('b');
      }),
      // Luchta holds this grant back until a has reported.
      timedUnit(timeline, 'c.test.ts', async () => fileResult('c')),
    ]);
    const granted: RunSubtask[] = [];
    const echoed: [string, number][] = [];
    await driveSubtaskWorker(worker, [runLine(cwd)], {
      firstGrant: Number.MAX_SAFE_INTEGER - 2,
      holdGrant: key => key === '2',
      onGrant: grant => granted.push(grant),
      onFrame: (frame, releaseHeld) => {
        if (frame.type === 'subtaskDone') {
          echoed.push([frame.key, frame.grant]);
          timeline.push(`subtaskDone:${frame.key}`);
          if (frame.key === '0') {
            releaseHeld();
            setTimeout(bGate.resolve, 10);
          }
        } else if (frame.type === 'done') {
          timeline.push(`done:${frame.exitCode}`);
        }
      },
    });
    assert.deepEqual(
      echoed.sort(),
      granted.map(({ key, grant }) => [key, grant]).sort(),
    );
    assert.equal(echoed.length, 3);
    const at = (event: string): number => {
      const index = timeline.indexOf(event);
      assert.notEqual(index, -1, event);
      return index;
    };
    // Each subtaskDone follows its own unit's end; a's does not wait for b.
    assert.ok(at('end:a.test.ts') < at('subtaskDone:0'));
    assert.ok(at('subtaskDone:0') < at('end:b.test.ts'));
    assert.ok(at('end:b.test.ts') < at('subtaskDone:1'));
    assert.ok(at('subtaskDone:0') < at('start:c.test.ts'));
    assert.ok(at('end:c.test.ts') < at('subtaskDone:2'));
    assert.equal(at('done:1'), timeline.length - 1);
  },
);

test("without an offer the units run through the worker's queue", bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const worker = workerFor([testUnit('a.test.ts')]);
  const frames = await driveSubtaskWorker(worker, [runLine(cwd, false)]);
  assert.deepEqual(
    frames.map(frame => frame.type),
    ['report', 'done'],
  );
});

for (const [name, options] of [
  ['subtasks: false', { subtasks: false }],
  ['LUCHTA_TEST_SUBTASKS=off', { env: { LUCHTA_TEST_SUBTASKS: 'off' } }],
] as const) {
  test(`${name} keeps an offered run on the queue`, bounded, async t => {
    const cwd = await testPackage(t, 'fake');
    const worker = workerFor([testUnit('a.test.ts')], options);
    const frames = await driveSubtaskWorker(worker, [runLine(cwd)]);
    assert.deepEqual(
      frames.map(frame => frame.type),
      ['report', 'done'],
    );
  });
}

test('a unit sees the concurrency and the weight granted to it', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const seen: number[] = [];
  const worker = workerFor([
    testUnit('a.test.ts', {
      subtaskWeight: 3,
      run: async ctx => {
        seen.push(ctx.scheduler.concurrency, ctx.scheduler.heldSubtaskWeight());
        return fileResult('a.test.ts');
      },
    }),
  ]);
  await driveSubtaskWorker(worker, [runLine(cwd)]);
  assert.deepEqual(seen, [4, 3]);
});

test("two workers' queues are independent", bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const bothRunning = deferred();
  let running = 0;
  const unit = testUnit('a.test.ts', {
    run: async () => {
      running += 1;
      if (running === 2) {
        bothRunning.resolve();
      }
      await bothRunning.promise;
      return fileResult('a.test.ts');
    },
  });
  const run = () =>
    workerFor([unit], { concurrency: 1 }).run(testRequest(cwd), fakeJob().ctx);
  assert.deepEqual(await Promise.all([run(), run()]), [
    { exitCode: 0 },
    { exitCode: 0 },
  ]);
});

for (const subtasks of [false, true]) {
  const mode = subtasks ? 'subtask mode' : 'the queue';
  test(`aborting in ${mode} fails the waiting units without running them`, bounded, async t => {
    const cwd = await testPackage(t, 'fake');
    const started: string[] = [];
    const finished: string[][] = [];
    const untilAborted = (file: string) =>
      testUnit(file, {
        run: async ctx => {
          started.push(file);
          await new Promise(resolve =>
            ctx.signal.addEventListener('abort', resolve, { once: true }),
          );
          return fileResult(file, false);
        },
      });
    const files = ['a.test.ts', 'b.test.ts', 'c.test.ts'];
    const worker = createTestRunnerWorker({
      runners: [
        fakeRunner('fake', files.map(untilAborted), {
          finish: results => {
            finished.push(results.map(result => result.file));
          },
        }),
      ],
      concurrency: 1,
      env: {},
    });
    const job = fakeJob({ subtasks });
    const running = worker.run(testRequest(cwd), job.ctx);
    const grants: RunSubtask[] = [];
    if (subtasks) {
      await waitUntil(() => job.announced().length === 3);
      grants.push(job.grant('0'));
    }
    await waitUntil(() => started.length === 1);
    job.abort();
    if (subtasks) {
      // Sent before Luchta knew the worker was stopping.
      grants.push(job.grant('1'));
    }
    assert.deepEqual(await running, { exitCode: 1 });
    assert.deepEqual(started, ['a.test.ts']);
    assert.deepEqual(finished, [files]);
    assert.equal(job.report().results.summary.failed, 3);
    assert.deepEqual(
      job.stderr().split('\n').filter(line => !line.startsWith('Returning')),
      ['b.test.ts', 'c.test.ts'].map(
        file => `${file}: The worker shut down before the file ran`,
      ),
    );
    assert.deepEqual(
      job.frames
        .flatMap(frame => (frame.type === 'subtaskDone' ? [frame.grant] : []))
        .sort(),
      grants.map(grant => grant.grant),
    );
  });
}
