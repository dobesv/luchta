import { errorDetail } from '../errors.ts';
import type { FileResult, PackagePlan, RunnerContext } from '../types.ts';

type Log = Pick<RunnerContext, 'stderr'>;

/** A plan and the runner that made it. */
export interface RunnerPlan {
  runnerName: string;
  plan: PackagePlan;
}

/** What to print when a runner's `plan`, `finish` or another hook fails. */
export const runnerFailure = (
  runnerName: string,
  hook: string,
  error: unknown,
): string => `test runner ${runnerName}: ${hook} failed: ${errorDetail(error)}`;

/**
 * Finishes every plan in order. It is a plan's only chance to give back what it
 * holds, so each plan a runner returns must come through here exactly once,
 * with no results when its units never got as far as running. A plan that fails
 * to finish doesn't fail the task.
 */
export const finishPlans = async (
  log: Log,
  plans: readonly RunnerPlan[],
  resultsOf: (plan: PackagePlan) => readonly FileResult[] = () => [],
): Promise<void> => {
  for (const { runnerName, plan } of plans) {
    try {
      await plan.finish?.(resultsOf(plan));
    } catch (error) {
      log.stderr(runnerFailure(runnerName, 'finish', error));
    }
  }
};
