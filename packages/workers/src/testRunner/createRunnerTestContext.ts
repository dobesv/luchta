import path from 'node:path';
import { targetFromRequest } from '../runtime/target.ts';
import { createChildRunner } from './child/createChildRunner.ts';
import { buildTestTask, readManifest } from './script/buildTestTask.ts';
import type { RunnerContext, TestTask } from './types.ts';

export interface RunnerTestContextOptions {
  /** A package directory with a package.json. */
  cwd: string;
  /** The script the task runs. Defaults to `test`. */
  script?: string;
  /** The task's environment. Defaults to none. */
  env?: Record<string, string>;
  /** Aborts `ctx.signal` and kills running children. */
  signal?: AbortSignal;
  /** `ctx.scheduler.concurrency`. Defaults to 1. */
  concurrency?: number;
}

export interface RunnerTestContext {
  /** The task a runner's `plan` would get for this package and script. */
  task: TestTask;
  /** A working context: `runChild` starts real processes. */
  ctx: RunnerContext;
  /**
   * Lines written through `ctx.stdout` and by children, in order, less those a
   * `runChild` callback took by returning `true`.
   */
  stdout: string[];
  /** The same for stderr. */
  stderr: string[];
}

/** A context with real children that keeps the lines it is given. */
export const recordingContext = (
  signal: AbortSignal,
  concurrency: number,
): Omit<RunnerTestContext, 'task'> => {
  const children = createChildRunner();
  const stdout: string[] = [];
  const stderr: string[] = [];
  const ctx: RunnerContext = {
    signal,
    stdout: line => void stdout.push(line),
    stderr: line => void stderr.push(line),
    runChild: (cmd, args, options) =>
      children.runChild(ctx, cmd, args, options),
    scheduler: { concurrency, heldSubtaskWeight: () => 0 },
  };
  return { ctx, stdout, stderr };
};

/**
 * What a `TestRunner` gets from the worker for one package, to test the runner
 * without a worker. Rejects when the package's `package.json` can't be read.
 */
export const createRunnerTestContext = async ({
  cwd,
  script = 'test',
  env = {},
  signal = new AbortController().signal,
  concurrency = 1,
}: RunnerTestContextOptions): Promise<RunnerTestContext> => {
  const packageDir = path.resolve(cwd);
  const { name = '' } = await readManifest(packageDir);
  const target = targetFromRequest({
    id: `${name}#${script}`,
    command: script,
    cwd: packageDir,
    env,
  });
  return {
    task: await buildTestTask(target),
    ...recordingContext(signal, concurrency),
  };
};
