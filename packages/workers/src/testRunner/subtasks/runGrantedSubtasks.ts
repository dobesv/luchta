import type { JobSubtasks } from '../../runtime/worker.ts';
import { shutDownError } from '../errors.ts';
import type { Trace, TraceEvent } from '../schedule/createTrace.ts';
import type { QueueTask } from '../schedule/QueueTask.ts';
import type { HeldWeight } from './createHeldWeight.ts';
import type { PlannedSubtask } from './PlannedSubtask.ts';
import { runWithinWeight } from './runWithinWeight.ts';

export interface GrantedSubtaskOptions<Result> {
  packageId: string;
  signal: AbortSignal;
  /** Counts each grant's weight while its units run. */
  heldWeight: HeldWeight;
  trace: Trace;
  /** The result of a unit that threw, or that will never run. */
  failed(task: QueueTask<Result>, cause: unknown): Result;
  warn(message: string): void;
}

/** Runs one key's units once its weight is granted. */
const runKey = async <Result>(
  subtask: PlannedSubtask<QueueTask<Result>>,
  grantedWeight: number,
  options: GrantedSubtaskOptions<Result>,
): Promise<Result[]> => {
  const release = options.heldWeight.hold(grantedWeight);
  const trace = (event: TraceEvent['event'], task: QueueTask<Result>): void =>
    options.trace(task, {
      event,
      mode: 'subtask',
      package: options.packageId,
      file: task.label,
      kind: task.kind,
      // Luchta can grant less than the unit asked for.
      weight: Math.min(task.subtaskWeight, grantedWeight),
      capacity: grantedWeight,
      key: subtask.key,
    });
  try {
    for (const task of subtask.tasks) {
      trace('eligible', task);
    }
    const settled = await runWithinWeight(
      subtask.tasks.map(task => async () => {
        // A grant can cover fewer units than the key holds, so some may still
        // be waiting when the worker shuts down.
        if (options.signal.aborted) {
          throw shutDownError();
        }
        trace('started', task);
        try {
          return await task.run();
        } finally {
          trace('finished', task);
        }
      }),
      grantedWeight,
    );
    return settled.map((outcome, index) =>
      outcome.status === 'fulfilled'
        ? outcome.value
        : options.failed(subtask.tasks[index]!, outcome.reason),
    );
  } finally {
    release();
  }
};

/**
 * Announces the planned subtasks and runs each one's units once Luchta grants
 * it, within the granted weight. Resolves with every unit's result, in plan
 * order. Call it at most once per run: subtask keys must be unique.
 *
 * A key's `subtaskDone` echoes its grant and goes out only after every unit in
 * it has settled, and a failing unit is recorded as a failed result rather than
 * stopping anything, so the returned promise settles only once every announced
 * key has run and been reported. It rejects only if `failed` itself throws. If
 * the worker shuts down first, keys that were never granted count as failures.
 * A grant that matches nothing to run (an unknown key, or a key already run or
 * failed) is echoed at once, so every grant Luchta sends gets its
 * `subtaskDone`.
 */
export const runGrantedSubtasks = async <Result>(
  subtasks: JobSubtasks,
  planned: readonly PlannedSubtask<QueueTask<Result>>[],
  options: GrantedSubtaskOptions<Result>,
): Promise<Result[]> => {
  if (planned.length === 0) {
    return [];
  }

  // The keys nothing has run or failed yet, and how to settle each one.
  type Work = (
    subtask: PlannedSubtask<QueueTask<Result>>,
  ) => Promise<Result[]>;
  const unclaimed = new Map<string, (work: Work) => void>();
  const keyResults = planned.map(
    subtask =>
      new Promise<Result[]>(resolve => {
        unclaimed.set(subtask.key, work => resolve(work(subtask)));
      }),
  );
  const claim = (key: string) => {
    const settle = unclaimed.get(key);
    unclaimed.delete(key);
    return settle;
  };

  const failUngranted = (): void => {
    const cause = shutDownError();
    for (const key of [...unclaimed.keys()]) {
      claim(key)?.(async subtask =>
        subtask.tasks.map(task => options.failed(task, cause)),
      );
    }
  };

  // Grant tokens whose units are running and whose subtaskDone is still owed.
  const inFlight = new Set<number>();
  subtasks.onGrant(grant => {
    const settle = claim(grant.key);
    if (!settle) {
      if (inFlight.has(grant.grant)) {
        // The same grant again: its subtaskDone goes out when the key settles,
        // and echoing it now would free weight the units still use.
        options.warn(
          `Ignoring repeated subtask grant ${grant.key} (grant ${grant.grant})`,
        );
        return;
      }
      // Protocol v1 wants a subtaskDone for every grant received. Nothing runs
      // under this one, so hand its weight straight back.
      options.warn(
        `Returning unexpected subtask grant ${grant.key} (grant ${grant.grant})`,
      );
      subtasks.done(grant);
      return;
    }
    inFlight.add(grant.grant);
    settle(subtask =>
      runKey(subtask, grant.weight, options).finally(() => {
        inFlight.delete(grant.grant);
        subtasks.done(grant);
      }),
    );
  });
  // Before listening for abort: a spawn that throws ends the run, and must not
  // leave a listener on the worker's signal.
  try {
    subtasks.spawn(planned.map(({ key, weight }) => ({ key, weight })));
  } catch (error) {
    // A later grant must not start units of a run that has ended.
    unclaimed.clear();
    throw error;
  }
  options.signal.addEventListener('abort', failUngranted, { once: true });
  if (options.signal.aborted) {
    failUngranted();
  }

  // Wait for every key even if one rejects: the run must not end while units
  // are still running.
  const outcomes = await Promise.allSettled(keyResults);
  options.signal.removeEventListener('abort', failUngranted);
  return outcomes.flatMap(outcome => {
    if (outcome.status === 'rejected') {
      throw outcome.reason;
    }
    return outcome.value;
  });
};
