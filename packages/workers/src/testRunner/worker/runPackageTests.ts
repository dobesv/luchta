import type { Target } from '../../runtime/target.ts';
import type { JobContext, RunResult } from '../../runtime/worker.ts';
import { findRepoRoot } from '../../sarif/findRepoRoot.ts';
import { buildCtrf } from '../ctrf/buildCtrf.ts';
import { errorDetail, shutDownError } from '../errors.ts';
import { withPackageSlot } from '../schedule/createPackageSlots.ts';
import { buildTestTask } from '../script/buildTestTask.ts';
import type { FileResult, RunnerContext, TestTask } from '../types.ts';
import { finishPlans, type RunnerPlan } from './finishPlans.ts';
import { planPackageTests, type PackageTests } from './planPackageTests.ts';
import {
  failedUnit,
  runPackageUnits,
  subtaskModeFor,
  type WorkerInstance,
} from './runPackageUnits.ts';
import type { StageEvent } from './workerSettings.ts';

type RunUnits = () => Promise<FileResult[]>;

const allPassed = (results: readonly FileResult[]): boolean =>
  results.every(result => result.passed);

const runnerContext = (
  job: JobContext,
  { children, heldWeight, scheduler }: WorkerInstance,
): RunnerContext => ({
  signal: job.signal,
  stdout: line => job.stdout(line),
  stderr: line => job.stderr(line),
  runChild: (cmd, args, options) => children.runChild(job, cmd, args, options),
  scheduler: {
    concurrency: scheduler.concurrency,
    heldSubtaskWeight: () => heldWeight.held(),
  },
});

/** Runs a hook of the project's own, whose failure must not fail the task. */
const runHook = async (
  job: JobContext,
  hook: () => void | Promise<void>,
): Promise<void> => {
  try {
    await hook();
  } catch (error) {
    job.stderr(errorDetail(error));
  }
};

const timeStage = async <Result>(
  stage: StageEvent['stage'],
  task: TestTask,
  job: JobContext,
  { onStage }: WorkerInstance,
  run: () => Promise<Result>,
  succeeded: (result: Result) => boolean = () => true,
): Promise<Result> => {
  // Not awaited here, so that a slow hook doesn't hold up the stage.
  const startHook = runHook(job, () => onStage?.({ stage, phase: 'start', task }));
  const started = performance.now();
  let ok = false;
  try {
    const result = await run();
    ok = succeeded(result);
    return result;
  } finally {
    const durationMs = performance.now() - started;
    await startHook;
    await runHook(job, () =>
      onStage?.({ stage, phase: 'end', task, durationMs, ok }),
    );
  }
};

/** Runs `run` while holding every plan's slot, taken in the worker's order. */
const inPackageSlots = (
  plans: readonly RunnerPlan[],
  job: JobContext,
  instance: WorkerInstance,
  run: RunUnits,
): Promise<FileResult[]> => {
  const slots = instance.slotOrder(plans.flatMap(({ plan }) => plan.slot ?? []));
  const subtasks = subtaskModeFor(job, instance.settings);
  return slots.reduceRight<RunUnits>(
    (inner, slot, index) => () =>
      // Only the first wait has weight to give back.
      withPackageSlot(job, slot, index === 0 ? subtasks : undefined, inner),
    run,
  )();
};

const runPlannedTests = async (
  task: TestTask,
  { plans, units }: PackageTests,
  job: JobContext,
  ctx: RunnerContext,
  instance: WorkerInstance,
): Promise<FileResult[]> => {
  let started = false;
  const runThenFinish = async (run: RunUnits): Promise<FileResult[]> => {
    started = true;
    let results: FileResult[] = [];
    try {
      results = await timeStage('execution', task, job, instance, run, allPassed);
      return results;
    } finally {
      await finishPlans(job, plans, plan =>
        results.filter((_, index) => units[index]?.plan === plan),
      );
    }
  };

  try {
    return await inPackageSlots(plans, job, instance, () =>
      runThenFinish(() =>
        runPackageUnits(task, units, job, ctx, instance),
      ),
    );
  } catch (error) {
    if (started) {
      throw error;
    }
    // The wait for a slot ended without one, as it does on shutdown. The units
    // still need results and the plans still need finishing.
    const cause = job.signal.aborted ? shutDownError() : error;
    return runThenFinish(async () => {
      if (units.length === 0) {
        // No result could say that the task failed.
        throw cause;
      }
      return units.map(({ file }) => failedUnit(job, task, file, cause));
    });
  }
};

/** Runs one task: plans it, runs its units and attaches their CTRF report. */
export const runPackageTests = async (
  target: Target,
  job: JobContext,
  instance: WorkerInstance,
): Promise<RunResult> => {
  const ctx = runnerContext(job, instance);
  try {
    const task = await buildTestTask(target);
    const tests = await timeStage('discovery', task, job, instance, () =>
      planPackageTests(
        task,
        instance.runners,
        instance.settings.unrecognized,
        ctx,
      ),
    );
    const start = Date.now();
    const results = await runPlannedTests(task, tests, job, ctx, instance);
    // The clock can be set back while the tests run.
    const stop = Math.max(start, Date.now());
    job.report(
      'report.ctrf.json',
      'application/vnd.ctrf+json',
      JSON.stringify(
        buildCtrf(results, findRepoRoot(target.cwd), { start, stop }),
      ),
    );
    return { exitCode: allPassed(results) ? 0 : 1 };
  } catch (error) {
    job.stderr(errorDetail(error));
    return { exitCode: 1 };
  }
};
