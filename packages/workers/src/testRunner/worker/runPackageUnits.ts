import path from 'node:path';
import type { JobContext, JobSubtasks } from '../../runtime/worker.ts';
import { findRepoRoot } from '../../sarif/findRepoRoot.ts';
import type { ChildRunner } from '../child/createChildRunner.ts';
import { errorDetail } from '../errors.ts';
import type { SlotOrder } from '../schedule/createPackageSlots.ts';
import type { Scheduler } from '../schedule/createScheduler.ts';
import type { Trace } from '../schedule/createTrace.ts';
import type { QueueTask } from '../schedule/QueueTask.ts';
import { withTaskProgress } from '../schedule/withTaskProgress.ts';
import type { HeldWeight } from '../subtasks/createHeldWeight.ts';
import { planSubtasks } from '../subtasks/planSubtasks.ts';
import { runGrantedSubtasks } from '../subtasks/runGrantedSubtasks.ts';
import { thrownUnitResult } from '../subtasks/thrownUnitResult.ts';
import type { FileResult, RunnerContext, TestRunner, TestTask } from '../types.ts';
import { checkedResult } from './checkedResult.ts';
import type { PlannedUnit } from './planPackageTests.ts';
import type { TestRunnerWorkerOptions, WorkerSettings } from './workerSettings.ts';

/** What one worker's runs share. */
export interface WorkerInstance {
  runners: readonly TestRunner[];
  settings: WorkerSettings;
  scheduler: Scheduler;
  trace: Trace;
  heldWeight: HeldWeight;
  children: ChildRunner;
  slotOrder: SlotOrder;
  onStage: TestRunnerWorkerOptions['onStage'];
}

/** The job's subtask API when its units should run through Luchta's budget. */
export const subtaskModeFor = (
  job: Pick<JobContext, 'subtasks'>,
  settings: Pick<WorkerSettings, 'subtasks'>,
): JobSubtasks | undefined => (settings.subtasks ? job.subtasks : undefined);

/** The result of a unit that threw or never ran, which goes to stderr too. */
export const failedUnit = (
  job: Pick<JobContext, 'stderr'>,
  { target }: TestTask,
  file: string,
  cause: unknown,
): FileResult => {
  const shown = path.isAbsolute(file)
    ? path.relative(findRepoRoot(target.cwd), file)
    : file;
  job.stderr(`${shown}: ${errorDetail(cause)}`);
  return thrownUnitResult(file, cause);
};

/**
 * Runs a package's units, through Luchta's weight budget when the run was
 * offered subtasks and they are on, else through the worker's own queue.
 * Resolves once every unit has settled, with the results in the units' order.
 * Call it at most once per run: subtask keys must be unique.
 */
export const runPackageUnits = async (
  task: TestTask,
  units: readonly PlannedUnit[],
  job: JobContext,
  ctx: RunnerContext,
  instance: WorkerInstance,
): Promise<FileResult[]> => {
  const packageId = task.target.packageName ?? task.target.cwd;
  const tasks = withTaskProgress(
    units.map(({ file, weight, subtaskWeight, unit }) => ({
      kind: unit.kind,
      weight,
      subtaskWeight,
      label: file,
      run: async () => checkedResult(await unit.run(ctx)),
    })),
    snapshot => job.progress(snapshot),
  );
  const failed = (
    { label = packageId }: QueueTask<FileResult>,
    cause: unknown,
  ): FileResult => failedUnit(job, task, label, cause);

  const subtasks = subtaskModeFor(job, instance.settings);
  if (!subtasks) {
    return Promise.all(
      instance.scheduler.enqueue(packageId, tasks, {
        signal: job.signal,
        failed,
      }),
    );
  }
  return runGrantedSubtasks(
    subtasks,
    planSubtasks(tasks, instance.settings.subtaskBatch),
    {
      packageId,
      signal: job.signal,
      heldWeight: instance.heldWeight,
      trace: instance.trace,
      failed,
      warn: message => job.stderr(message),
    },
  );
};
