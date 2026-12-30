import os from 'node:os';
import { describeValue } from '../errors.ts';
import { defaultTestConcurrency } from '../schedule/defaultTestConcurrency.ts';
import {
  checkPositiveInteger,
  readPositiveInteger,
} from '../schedule/readPositiveInteger.ts';
import type { TestRunner, TestTask } from '../types.ts';

export type StageEvent =
  | { stage: 'discovery' | 'execution'; phase: 'start'; task: TestTask }
  | {
      stage: 'discovery' | 'execution';
      phase: 'end';
      task: TestTask;
      durationMs: number;
      /** False when the stage threw, or when a unit failed. */
      ok: boolean;
    };

export interface TestRunnerWorkerOptions {
  /** Asked in order; every runner that returns a plan contributes to the run. */
  runners: readonly TestRunner[];
  /**
   * The capacity of the worker's own queue. Defaults to
   * `LUCHTA_TEST_CONCURRENCY`, else to a number the machine's CPUs and memory
   * allow.
   */
  concurrency?: number;
  /**
   * Whether to run units as subtasks when Luchta offers them. Defaults to true
   * unless `LUCHTA_TEST_SUBTASKS` is `0`, `false`, `off` or `no`.
   */
  subtasks?: boolean;
  /** How many weight-1 units of one kind may share a subtask. Defaults to 1. */
  subtaskBatch?: number;
  /** Where to append trace events. Defaults to `LUCHTA_TEST_TRACE`. */
  tracePath?: string;
  /**
   * What to do with a task that has a command no runner covers: fail it before
   * anything runs (the default), or run what is covered and skip the rest.
   */
  unrecognized?: 'fail' | 'pass';
  /**
   * Called at the start and at the end of each stage. A stage that throws still
   * ends, and a task that fails in discovery has no execution stage. A failure
   * in the hook doesn't affect the task.
   *
   * A promise it returns must settle. The stage runs while the one for its start
   * is pending, but its end isn't reported, and the task doesn't go on, until
   * that has settled. The one for the end is awaited too.
   */
  onStage?(event: StageEvent): void;
  /** Where the variables above are read, once. Defaults to `process.env`. */
  env?: Record<string, string | undefined>;
}

export interface WorkerSettings {
  concurrency: number;
  subtasks: boolean;
  subtaskBatch: number;
  tracePath: string | undefined;
  unrecognized: 'fail' | 'pass';
}

// The opposites of the 1/true/on that Luchta's own env switches accept.
const offValues = new Set(['0', 'false', 'off', 'no']);

/** The worker's options with the environment and the defaults filled in. */
export const workerSettings = (
  options: TestRunnerWorkerOptions,
): WorkerSettings => {
  const { unrecognized = 'fail' } = options;
  // A misspelt value would otherwise let what no runner covers pass.
  if (unrecognized !== 'fail' && unrecognized !== 'pass') {
    throw new TypeError(
      `unrecognized must be 'fail' or 'pass', got ${describeValue(unrecognized)}`,
    );
  }
  const env = options.env ?? process.env;
  const subtasksSwitch = env.LUCHTA_TEST_SUBTASKS?.trim().toLowerCase() ?? '';
  return {
    concurrency: checkPositiveInteger(
      'concurrency',
      options.concurrency ??
        readPositiveInteger(
          env,
          'LUCHTA_TEST_CONCURRENCY',
          defaultTestConcurrency(os.cpus().length, os.totalmem()),
        ),
    ),
    subtasks: options.subtasks ?? !offValues.has(subtasksSwitch),
    subtaskBatch: checkPositiveInteger('subtaskBatch', options.subtaskBatch ?? 1),
    tracePath: options.tracePath ?? env.LUCHTA_TEST_TRACE,
    unrecognized,
  };
};
