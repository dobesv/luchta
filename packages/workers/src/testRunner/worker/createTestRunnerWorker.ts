import { targetFromRequest } from '../../runtime/target.ts';
import type { Worker } from '../../runtime/worker.ts';
import { createChildRunner } from '../child/createChildRunner.ts';
import { createSlotOrder } from '../schedule/createPackageSlots.ts';
import { createScheduler } from '../schedule/createScheduler.ts';
import { createTrace } from '../schedule/createTrace.ts';
import { createHeldWeight } from '../subtasks/createHeldWeight.ts';
import type { TestRunner } from '../types.ts';
import { runnerFailure } from './finishPlans.ts';
import { runPackageTests } from './runPackageTests.ts';
import type { WorkerInstance } from './runPackageUnits.ts';
import { workerSettings, type TestRunnerWorkerOptions } from './workerSettings.ts';

/** Calls each runner's `hook` in turn. One that fails doesn't stop the rest. */
const callEach = async (
  runners: readonly TestRunner[],
  hook: 'purge' | 'shutdown',
): Promise<void> => {
  for (const runner of runners) {
    try {
      await runner[hook]?.();
    } catch (error) {
      // No job is running, so there is no task log to write to.
      process.stderr.write(`${runnerFailure(runner.name, hook, error)}\n`);
    }
  }
};

/**
 * A worker that runs a package's test script file by file, with `runners`
 * supplying the files and the way to run each one.
 */
export const createTestRunnerWorker = (
  options: TestRunnerWorkerOptions,
): Worker => {
  const { runners } = options;
  const settings = workerSettings(options);
  const trace = createTrace(settings.tracePath);
  const instance: WorkerInstance = {
    runners,
    settings,
    trace,
    scheduler: createScheduler({ concurrency: settings.concurrency, trace }),
    heldWeight: createHeldWeight(),
    children: createChildRunner(),
    slotOrder: createSlotOrder(),
    onStage: event => options.onStage?.(event),
  };
  return {
    run: (request, job) =>
      runPackageTests(targetFromRequest(request), job, instance),
    // The runtime calls this only when no job is in flight.
    purge: () => callEach(runners, 'purge'),
    shutdown: async () => {
      instance.children.terminateAll();
      await callEach(runners, 'shutdown');
    },
    // The queue, or Luchta's budget, is the only limit. A second one here would
    // keep packages from reaching the queue, which takes them in turn.
    maxConcurrency: Number.MAX_SAFE_INTEGER,
  };
};
