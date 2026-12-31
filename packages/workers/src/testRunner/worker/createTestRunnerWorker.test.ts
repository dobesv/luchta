import assert from 'node:assert/strict';
import { rm } from 'node:fs/promises';
import path from 'node:path';
import { test } from 'node:test';
import driveSubtaskWorker from '../../runtime/testing/driveSubtaskWorker.ts';
import { nodeTestRunner } from '../nodeTest/nodeTestRunner.ts';
import { createPackageSlots } from '../schedule/createPackageSlots.ts';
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
import type {
  FileResult,
  PackageSlots,
  TestRunner,
  TestUnit,
} from '../types.ts';
import { createTestRunnerWorker } from './createTestRunnerWorker.ts';
import type { StageEvent, TestRunnerWorkerOptions } from './workerSettings.ts';

const workerFor = (
  runners: readonly TestRunner[],
  options: Partial<TestRunnerWorkerOptions> = {},
) => createTestRunnerWorker({ runners, concurrency: 4, env: {}, ...options });

/** A unit that adds its file to `ran`. */
const recordedUnit = (ran: string[], file: string, passed = true) =>
  testUnit(file, {
    run: async () => {
      ran.push(file);
      return fileResult(file, passed);
    },
  });

test('the worker leaves limiting to its queue and Luchta', () => {
  assert.equal(workerFor([]).maxConcurrency, Number.MAX_SAFE_INTEGER);
});

test('a task no runner recognises fails, naming the script and the runners', bounded, async t => {
  const cwd = await testPackage(t, 'mystery --all');
  const ran: string[] = [];
  const units = [recordedUnit(ran, 'a')];
  const job = fakeJob();
  const worker = workerFor([fakeRunner('one', units), fakeRunner('two', units)]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  for (const text of ['mystery --all', 'one-runner', 'two-runner']) {
    assert.ok(job.stderr().includes(text), text);
  }
  assert.deepEqual(ran, []);
});

test('a task whose script does not exist fails', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const job = fakeJob();
  const worker = workerFor([fakeRunner('fake', [])]);
  const request = { ...testRequest(cwd), command: 'missing' };
  assert.deepEqual(await worker.run(request, job.ctx), { exitCode: 1 });
  assert.match(job.stderr(), /"missing".*fake-runner/);
});

test('a command no plan covers fails the task before anything runs', bounded, async t => {
  const cwd = await testPackage(t, 'tsc --noEmit && node --test');
  const ran: string[] = [];
  const job = fakeJob();
  const worker = workerFor([fakeRunner('node', [recordedUnit(ran, 'a')])]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  assert.match(job.stderr(), /tsc --noEmit/);
  assert.deepEqual(ran, []);
});

for (const passed of [true, false]) {
  test(`unrecognized: 'pass' runs the covered units, which ${passed ? 'pass' : 'fail'}`, bounded, async t => {
    const cwd = await testPackage(t, 'tsc --noEmit && node --test');
    const ran: string[] = [];
    const worker = workerFor(
      [fakeRunner('node', [recordedUnit(ran, 'a', passed)])],
      { unrecognized: 'pass' },
    );
    assert.deepEqual(await worker.run(testRequest(cwd), fakeJob().ctx), {
      exitCode: passed ? 0 : 1,
    });
    assert.deepEqual(ran, ['a']);
  });
}

test("unrecognized: 'pass' passes a task no runner covers and says what it skipped", bounded, async t => {
  const cwd = await testPackage(t, 'tsc --noEmit');
  const job = fakeJob();
  const worker = workerFor([fakeRunner('node', [])], { unrecognized: 'pass' });
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 0 });
  assert.match(job.stderr(), /Skipping.*tsc --noEmit/);
});

test('two runners run their own commands into one report, and finish gets its own results', bounded, async t => {
  const cwd = await testPackage(t, 'one && two', {
    'small.test.ts': '',
    'medium.test.ts': '12345',
    'large.test.ts': '1234567890',
  });
  const file = (name: string) => path.join(cwd, `${name}.test.ts`);
  const ran: string[] = [];
  const finished: Record<string, string[]> = {};
  const runner = (program: string, names: string[]) =>
    fakeRunner(
      program,
      names.map(name => recordedUnit(ran, file(name))),
      {
        finish: results => {
          finished[program] = results.map(result => result.file);
        },
      },
    );
  const job = fakeJob();
  const worker = workerFor(
    [runner('one', ['small', 'large']), runner('two', ['medium'])],
    { concurrency: 1 },
  );
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 0 });
  assert.deepEqual(ran, ['large', 'medium', 'small'].map(file));
  assert.deepEqual(finished, {
    one: [file('large'), file('small')],
    two: [file('medium')],
  });
  assert.equal(job.report().results.summary.tests, 3);
  assert.deepEqual(
    job.report().results.tests.map(entry => (entry as { name: string }).name),
    ['large', 'medium', 'small'].map(name => `${name}.test.ts › works`),
  );
  const snapshots = job.frames.filter(frame => frame.type === 'progress');
  const progress = { type: 'progress', id: 'pkg#test', skipped: 0, running: 0 };
  assert.deepEqual(snapshots[0], { ...progress, completed: 0, pending: 3 });
  assert.deepEqual(snapshots.at(-1), { ...progress, completed: 3, pending: 0 });
});

test('a plan that throws fails the task with the error on stderr', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const job = fakeJob();
  const worker = workerFor([
    {
      name: 'broken',
      plan: () => {
        throw new Error('bad flag');
      },
    },
  ]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  assert.match(job.stderr(), /^test runner broken: plan failed: Error: bad flag/);
});

for (const field of ['weight', 'subtaskWeight'] as const) {
  for (const value of [0, 1.5, -1]) {
    test(`a ${field} of ${value} fails the task before anything is announced`, bounded, async t => {
      const cwd = await testPackage(t, 'fake');
      const ran: string[] = [];
      const bad = { ...recordedUnit(ran, 'bad.test.ts'), [field]: value };
      const worker = workerFor([
        fakeRunner('fake', [recordedUnit(ran, 'good.test.ts'), bad]),
      ]);
      for (const subtasks of [false, true]) {
        const job = fakeJob({ subtasks });
        assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), {
          exitCode: 1,
        });
        assert.match(job.stderr(), new RegExp(`bad\\.test\\.ts.*${field}`, 'i'));
        assert.deepEqual(job.announced(), []);
      }
      assert.deepEqual(ran, []);
    });
  }
}

test('a finish that throws loses neither the report, the exit code nor the next finish', bounded, async t => {
  const cwd = await testPackage(t, 'one && two');
  const job = fakeJob();
  let secondFinished = false;
  const worker = workerFor([
    fakeRunner('one', [testUnit('a')], {
      finish: () => {
        throw new Error('cannot clean up');
      },
    }),
    fakeRunner('two', [], {
      finish: () => {
        secondFinished = true;
      },
    }),
  ]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 0 });
  assert.equal(job.report().results.summary.passed, 1);
  assert.match(job.stderr(), /test runner one-runner: finish failed: Error: cannot clean up/);
  assert.equal(secondFinished, true);
});

const throwingRunner: TestRunner = {
  name: 'broken',
  plan: () => {
    throw new Error('bad flag');
  },
};

for (const [name, script, second] of [
  ["a later runner's plan throws", 'one', throwingRunner],
  [
    "a later runner's plan rejects",
    'one',
    { name: 'broken', plan: () => Promise.reject(new Error('bad flag')) },
  ],
  ['a command is left uncovered', 'one && tsc', fakeRunner('two', [])],
  [
    'a unit has a bad weight',
    'one && two',
    fakeRunner('two', [testUnit('bad.test.ts', { weight: 0 })]),
  ],
] as const) {
  for (const finishFails of [false, true]) {
    test(`when ${name}, an earlier plan is finished once with no results${finishFails ? ', even if that throws' : ''}`, bounded, async t => {
      const cwd = await testPackage(t, script);
      const ran: string[] = [];
      const finished: unknown[] = [];
      const first = fakeRunner('one', [recordedUnit(ran, 'a')], {
        finish: results => {
          finished.push(results);
          if (finishFails) {
            throw new Error('cannot clean up');
          }
        },
      });
      const job = fakeJob();
      assert.deepEqual(
        await workerFor([first, second]).run(testRequest(cwd), job.ctx),
        { exitCode: 1 },
      );
      assert.deepEqual(finished, [[]]);
      assert.deepEqual(ran, []);
      assert.match(job.stderr(), /bad flag|tsc|bad\.test\.ts/);
      assert.equal(job.stderr().includes('cannot clean up'), finishFails);
    });
  }
}

test("unrecognized: 'pass' finishes a plan once, with its results", bounded, async t => {
  const cwd = await testPackage(t, 'one && tsc');
  const finished: string[][] = [];
  const runner = fakeRunner('one', [testUnit('a')], {
    finish: results => {
      finished.push(results.map(({ file }) => file));
    },
  });
  const worker = workerFor([runner], { unrecognized: 'pass' });
  assert.deepEqual(await worker.run(testRequest(cwd), fakeJob().ctx), {
    exitCode: 0,
  });
  assert.deepEqual(finished, [['a']]);
});

test('a unit that throws is a failed result and the others still run', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const ran: string[] = [];
  const job = fakeJob();
  const broken = testUnit('broken.test.ts', {
    run: () => {
      throw new Error('boom');
    },
  });
  const worker = workerFor([
    fakeRunner('fake', [broken, recordedUnit(ran, 'b.test.ts')]),
  ]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  assert.deepEqual(ran, ['b.test.ts']);
  const { summary } = job.report().results;
  assert.deepEqual([summary.passed, summary.failed], [1, 1]);
  assert.match(job.stderr(), /boom/);
});

test('a plan with no units passes, says so and reports no tests', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const job = fakeJob({ subtasks: true });
  const worker = workerFor([fakeRunner('fake', [])]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 0 });
  assert.match(job.stderr(), /no test files matched/i);
  assert.equal(job.report().results.summary.tests, 0);
  assert.deepEqual(job.announced(), []);
});

const recordedSlots = (timeline: string[], name: string): PackageSlots => {
  const slots = createPackageSlots(1);
  return {
    run: fn =>
      slots.run(async () => {
        timeline.push(`take ${name}`);
        try {
          return await fn();
        } finally {
          timeline.push(`free ${name}`);
        }
      }),
  };
};

test('slots are taken in runner order after one yield and held until finish has run', bounded, async t => {
  const cwd = await testPackage(t, 'one && two');
  const timeline: string[] = [];
  const runner = (program: string) =>
    fakeRunner(program, [testUnit(program)], {
      slot: recordedSlots(timeline, program),
      finish: async () => {
        await new Promise(resolve => setImmediate(resolve));
        timeline.push(`finish ${program}`);
      },
    });
  const worker = workerFor([runner('one'), runner('two')]);
  const line = { type: 'run', ...testRequest(cwd), subtasks: 1 };
  await driveSubtaskWorker(worker, [JSON.stringify(line)], {
    onFrame: frame => {
      if (frame.type === 'spawnSubtasks') {
        timeline.push(`spawn ${frame.subtasks.map(({ weight }) => weight)}`);
      } else if (frame.type === 'done') {
        timeline.push(`done ${frame.exitCode}`);
      }
    },
  });
  assert.deepEqual(timeline, [
    'spawn 0',
    'take one',
    'take two',
    'spawn 1,1',
    'finish one',
    'finish two',
    'free two',
    'free one',
    'done 0',
  ]);
});

test('two plans that share a slot take it once', bounded, async t => {
  const cwd = await testPackage(t, 'one && two');
  const slot = createPackageSlots(1);
  const worker = workerFor([
    fakeRunner('one', [testUnit('a')], { slot }),
    fakeRunner('two', [testUnit('b')], { slot }),
  ]);
  assert.deepEqual(await worker.run(testRequest(cwd), fakeJob().ctx), {
    exitCode: 0,
  });
});

for (const subtasks of [false, true]) {
  test(`aborting a run that waits for ${subtasks ? 'its weight to be released' : 'a slot'} fails its units and finishes`, bounded, async t => {
    const cwd = await testPackage(t, 'fake');
    const slot = createPackageSlots(1);
    const holder = deferred();
    void slot.run(() => holder.promise);
    const ran: string[] = [];
    let waiting = false;
    let finished: number | undefined;
    const worker = workerFor([
      fakeRunner('fake', [recordedUnit(ran, 'a')], {
        slot: {
          run: fn => {
            waiting = true;
            return slot.run(fn);
          },
        },
        finish: results => {
          finished = results.length;
        },
      }),
    ]);
    const job = fakeJob({ subtasks });
    const running = worker.run(testRequest(cwd), job.ctx);
    await waitUntil(() => waiting || job.announced().length === 1);
    job.abort();
    holder.resolve();
    assert.deepEqual(await running, { exitCode: 1 });
    assert.deepEqual(ran, []);
    assert.equal(finished, 1);
    assert.equal(job.report().results.summary.failed, 1);
    assert.equal(job.stderr(), 'a: The worker shut down before the file ran');
  });
}

/** What a test compares of an event: a start has no `ok` or duration. */
const stageSummary = (event: StageEvent) =>
  event.phase === 'end'
    ? [event.stage, event.phase, event.ok]
    : [event.stage, event.phase];

test('onStage hears of the start and end of each stage', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const events: StageEvent[] = [];
  const worker = workerFor([fakeRunner('fake', [testUnit('a')])], {
    onStage: event => events.push(event),
  });
  await worker.run(testRequest(cwd), fakeJob().ctx);
  assert.deepEqual(events.map(stageSummary), [
    ['discovery', 'start'],
    ['discovery', 'end', true],
    ['execution', 'start'],
    ['execution', 'end', true],
  ]);
  for (const event of events) {
    assert.equal(event.task.scriptName, 'test');
    assert.equal(event.task, events[0]!.task);
    if (event.phase === 'end') {
      assert.ok(event.durationMs >= 0);
    } else {
      assert.deepEqual(Object.keys(event).sort(), ['phase', 'stage', 'task']);
    }
  }
});

test('a stage starts before its work and ends after it', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const order: string[] = [];
  const unit = testUnit('a', {
    run: async () => {
      order.push('unit');
      return fileResult('a', false);
    },
  });
  const units = () => {
    order.push('plan');
    return [unit];
  };
  const worker = workerFor([fakeRunner('fake', units)], {
    onStage: event => order.push(stageSummary(event).join(' ')),
  });
  await worker.run(testRequest(cwd), fakeJob().ctx);
  assert.deepEqual(order, [
    'discovery start',
    'plan',
    'discovery end true',
    'execution start',
    'unit',
    'execution end false',
  ]);
});

test('a failed discovery is reported and no execution follows', bounded, async t => {
  const cwd = await testPackage(t, 'mystery');
  const events: StageEvent[] = [];
  const worker = workerFor([], { onStage: event => events.push(event) });
  await worker.run(testRequest(cwd), fakeJob().ctx);
  assert.deepEqual(events.map(stageSummary), [
    ['discovery', 'start'],
    ['discovery', 'end', false],
  ]);
});

for (const phase of ['start', 'end'] as const) {
  for (const [name, fail] of [
    ['throws', () => { throw new Error('no disk'); }],
    ['rejects', () => Promise.reject(new Error('no disk'))],
  ] as const) {
    test(`an onStage that ${name} at the ${phase} is reported and ignored`, bounded, async t => {
      const cwd = await testPackage(t, 'fake');
      const job = fakeJob();
      const seen: unknown[] = [];
      const worker = workerFor([fakeRunner('fake', [testUnit('a')])], {
        onStage: event => {
          seen.push(stageSummary(event));
          return event.phase === phase ? fail() : undefined;
        },
      });
      assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), {
        exitCode: 0,
      });
      assert.equal(job.stderr().match(/Error: no disk/g)?.length, 2);
      assert.deepEqual(seen, [
        ['discovery', 'start'],
        ['discovery', 'end', true],
        ['execution', 'start'],
        ['execution', 'end', true],
      ]);
    });
  }
}

test('a stage does not wait for its start hook', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const planned = deferred();
  const units = () => {
    planned.resolve();
    return [testUnit('a')];
  };
  const worker = workerFor([fakeRunner('fake', units)], {
    onStage: ({ stage, phase }) =>
      stage === 'discovery' && phase === 'start' ? planned.promise : undefined,
  });
  assert.deepEqual(await worker.run(testRequest(cwd), fakeJob().ctx), {
    exitCode: 0,
  });
});

for (const hook of ['purge', 'shutdown'] as const) {
  test(`${hook} calls every runner's in turn, past one that throws`, bounded, async t => {
    const written = t.mock.method(process.stderr, 'write', () => true);
    const called: string[] = [];
    const runner = (name: string, fails: boolean): TestRunner => ({
      name,
      plan: () => undefined,
      [hook]: async () => {
        called.push(`${name} starts`);
        await new Promise(resolve => setImmediate(resolve));
        called.push(`${name} ends`);
        if (fails) {
          throw new Error('stuck');
        }
      },
    });
    await workerFor([
      runner('first', true),
      { name: 'none', plan: () => undefined },
      runner('last', false),
    ])[hook]?.();
    const output = written.mock.calls.map(call => String(call.arguments[0]));
    written.mock.restore();
    assert.deepEqual(called, [
      'first starts',
      'first ends',
      'last starts',
      'last ends',
    ]);
    assert.match(output.join(''), new RegExp(`first.*${hook}.*stuck`));
  });
}

test("a unit's child runs in the job and shutdown ends it", { ...bounded, skip: process.platform === 'win32' }, async t => {
  const cwd = await testPackage(t, 'fake');
  const job = fakeJob();
  const worker = workerFor([
    fakeRunner('fake', [
      testUnit('a', {
        run: async ctx => {
          const { signal } = await ctx.runChild(
            process.execPath,
            ['-e', 'console.log("up"); setInterval(() => {}, 1000)'],
            { cwd, env: {} },
          );
          return fileResult('a', signal === undefined);
        },
      }),
    ]),
  ]);
  const running = worker.run(testRequest(cwd), job.ctx);
  await waitUntil(() =>
    job.frames.some(frame => frame.type === 'log' && frame.line === 'up'),
  );
  await worker.shutdown?.();
  assert.deepEqual(await running, { exitCode: 1 });
});

test('a package without a package.json fails, naming the file', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const manifest = path.join(cwd, 'package.json');
  await rm(manifest);
  const job = fakeJob();
  const ran: string[] = [];
  const worker = workerFor([fakeRunner('fake', [recordedUnit(ran, 'a')])]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  assert.ok(job.stderr().includes(`Cannot read ${manifest}`), job.stderr());
  assert.deepEqual(ran, []);
});

test('syntax the script reader does not know is named with its command', bounded, async t => {
  const cwd = await testPackage(t, 'node --test $(git ls-files)');
  const job = fakeJob();
  const worker = workerFor([nodeTestRunner()]);
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  assert.ok(
    job
      .stderr()
      .includes('"node --test $(git ls-files)" (its "$(...)" isn\'t supported)'),
    job.stderr(),
  );
});

const failingUnits: Record<string, { run: () => unknown; message: RegExp }> = {
  'throws an object without a prototype': {
    run: () => {
      throw Object.create(null);
    },
    message: /null prototype/,
  },
  'resolves to nothing': { run: () => undefined, message: /undefined/ },
  'resolves to a string': { run: () => 'passed', message: /passed/ },
  'resolves to a result without tests': {
    run: () => ({ file: 'bad', passed: true, durationMs: 1 }),
    message: /`tests`/,
  },
  'resolves to a result with an empty test': {
    run: () => ({ ...fileResult('bad'), tests: [null] }),
    message: /`tests`/,
  },
  'resolves to a result with a message that is no text': {
    run: () => ({
      ...fileResult('bad'),
      tests: [{ name: 'x', status: 'failed', message: { a: 1 } }],
    }),
    message: /`tests`/,
  },
  'resolves to a result that does not say if it passed': {
    run: () => ({ ...fileResult('bad'), passed: 'yes' }),
    message: /`passed`/,
  },
};

for (const [name, { run, message }] of Object.entries(failingUnits)) {
  for (const subtasks of [false, true]) {
    test(`a unit that ${name} fails alone${subtasks ? ' as a subtask' : ''}`, bounded, async t => {
      const cwd = await testPackage(t, 'fake');
      const bad = path.join(cwd, 'bad.test.ts');
      const good = path.join(cwd, 'good.test.ts');
      const job = fakeJob({ subtasks });
      const worker = workerFor([
        fakeRunner('fake', [
          testUnit(bad, { run: async () => run() as FileResult }),
          testUnit(good),
        ]),
      ]);
      const running = worker.run(testRequest(cwd), job.ctx);
      if (subtasks) {
        await waitUntil(() => job.announced().length === 2);
        job.grant('0');
        job.grant('1');
      }
      assert.deepEqual(await running, { exitCode: 1 });
      const { summary } = job.report().results;
      assert.deepEqual([summary.passed, summary.failed], [1, 1]);
      assert.match(job.stderr(), /^bad\.test\.ts: /);
      assert.match(job.stderr(), message);
    });
  }
}

for (const subtasks of [false, true]) {
  test(`packages that need the same slots in another order both finish${subtasks ? ' as subtasks' : ''}`, bounded, async t => {
    const slots = [createPackageSlots(1), createPackageSlots(1)];
    const packages = [
      await testPackage(t, 'one && two'),
      await testPackage(t, 'one && two'),
    ];
    // Until both wait, so that the first gets this slot while the second could
    // hold the other.
    const holder = deferred();
    void slots[0]!.run(() => holder.promise);
    // Each runner needs one slot for the first package, the other for the second.
    const runner = (program: string, first: number): TestRunner => {
      const { name, plan } = fakeRunner(program, [testUnit(program)]);
      return {
        name,
        plan: async (task, ctx) => {
          const slot = slots[(first + packages.indexOf(task.target.cwd)) % 2]!;
          return { ...(await plan(task, ctx))!, slot };
        },
      };
    };
    const worker = workerFor([runner('one', 0), runner('two', 1)]);
    const lines = packages.map((cwd, index) =>
      JSON.stringify({
        type: 'run',
        ...testRequest(cwd, `pkg${index}#test`),
        ...(subtasks && { subtasks: 1 }),
      }),
    );
    const running = driveSubtaskWorker(worker, lines);
    await new Promise(resolve => setTimeout(resolve, 200));
    holder.resolve();
    const frames = await running;
    assert.deepEqual(
      frames.flatMap(frame => (frame.type === 'done' ? [frame.exitCode] : [])),
      [0, 0],
    );
  });
}

test('a slot that fails fails a task without units, and finishes it once', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const finished: unknown[] = [];
  const events: StageEvent[] = [];
  const job = fakeJob();
  const worker = workerFor(
    [
      fakeRunner('fake', [], {
        slot: { run: () => Promise.reject(new Error('no slot')) },
        finish: results => void finished.push(results),
      }),
    ],
    { onStage: event => events.push(event) },
  );
  assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
  assert.match(job.stderr(), /no slot/);
  assert.deepEqual(finished, [[]]);
  assert.deepEqual(stageSummary(events.at(-1)!), ['execution', 'end', false]);
});

for (const field of ['weight', 'subtaskWeight'] as const) {
  test(`a ${field} over a u32 fails the task and names the runner`, bounded, async t => {
    const cwd = await testPackage(t, 'fake');
    const run = async (value: number) => {
      const job = fakeJob();
      const unit = testUnit('big.test.ts', { [field]: value });
      const worker = workerFor([fakeRunner('fake', [unit])]);
      return { result: await worker.run(testRequest(cwd), job.ctx), job };
    };
    const { result, job } = await run(2 ** 32);
    assert.deepEqual(result, { exitCode: 1 });
    assert.match(job.stderr(), /fake-runner.*big\.test\.ts.*eight.*4294967295/);
    assert.deepEqual((await run(2 ** 32 - 1)).result, { exitCode: 0 });
  });
}

test('a result that passed with a failed test fails the task', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const finished: boolean[] = [];
  const unit = testUnit('a', {
    run: async () => ({ ...fileResult('a', false), passed: true }),
  });
  const worker = workerFor([
    fakeRunner('fake', [unit], {
      finish: results => void finished.push(...results.map(({ passed }) => passed)),
    }),
  ]);
  assert.deepEqual(await worker.run(testRequest(cwd), fakeJob().ctx), {
    exitCode: 1,
  });
  assert.deepEqual(finished, [false]);
});

for (const [name, script] of [
  ['missing', undefined],
  ['blank', ' '],
] as const) {
  test(`a ${name} script fails even when a runner returns an empty plan`, bounded, async t => {
    const cwd = await testPackage(t, script ?? 'fake');
    const request = {
      ...testRequest(cwd),
      ...(script === undefined && { command: 'missing' }),
    };
    const runner: TestRunner = {
      name: 'eager',
      plan: () => ({ commands: [], units: [] }),
    };
    const job = fakeJob();
    assert.deepEqual(await workerFor([runner]).run(request, job.ctx), {
      exitCode: 1,
    });
    assert.match(job.stderr(), /no script "missing"|no command to run/);
    const passing = workerFor([runner], { unrecognized: 'pass' });
    assert.deepEqual(await passing.run(request, fakeJob().ctx), { exitCode: 0 });
  });
}

for (const [name, units, message] of [
  ['is undefined', [undefined], /units\[0\] is undefined/],
  ['is null', [testUnit('a'), null], /units\[1\] is null/],
  ['is a hole', new Array(1), /units\[0\] is undefined/],
  ['has no file', [{ ...testUnit('a'), file: undefined }], /units\[0\]\.file .*undefined/],
  ['has a file that is no text', [{ ...testUnit('a'), file: 1 }], /units\[0\]\.file .*1/],
] as const) {
  test(`a unit that ${name} fails the task while planning`, bounded, async t => {
    const cwd = await testPackage(t, 'fake');
    const events: StageEvent[] = [];
    const job = fakeJob();
    const runner = fakeRunner('fake', [], { units: units as unknown as TestUnit[] });
    const worker = workerFor([runner], { onStage: event => events.push(event) });
    assert.deepEqual(await worker.run(testRequest(cwd), job.ctx), { exitCode: 1 });
    assert.match(job.stderr(), /^test runner fake-runner: /);
    assert.match(job.stderr(), message);
    assert.deepEqual(stageSummary(events.at(-1)!), ['discovery', 'end', false]);
  });
}

test('the report says when the tests ran', bounded, async t => {
  const cwd = await testPackage(t, 'fake');
  const job = fakeJob();
  const before = Date.now();
  await workerFor([fakeRunner('fake', [testUnit('a')])]).run(testRequest(cwd), job.ctx);
  const { start, stop } = job.report().results.summary;
  assert.ok(before <= start! && start! <= stop! && stop! <= Date.now());
});
