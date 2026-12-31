import type { Target } from '../runtime/target.ts';

/** One test in a CTRF report, named relative to the file that holds it. */
export interface CtrfTest {
  name: string;
  status: 'passed' | 'failed' | 'skipped';
  message?: string;
  trace?: string;
  duration?: number;
}

/** What running one test file produced. */
export interface FileResult {
  /** The unit's file, an absolute path. */
  file: string;
  passed: boolean;
  tests: CtrfTest[];
  durationMs: number;
}

/** One simple command of a package script. */
export interface ScriptCommand {
  /** The command as written. */
  readonly text: string;
  /** The words after any assignments, with `${VAR}` references expanded. */
  readonly words: readonly string[];
  /** The leading `NAME=value` assignments. */
  readonly assignments: Readonly<Record<string, string>>;
  /**
   * Shell syntax the script reader doesn't understand, such as `$(...)` or `>`,
   * when the command or a reference that led to it has any. `words` then isn't
   * what a shell would run.
   */
  readonly unsupportedSyntax?: string;
}

/** One run of a package script. */
export interface TestTask {
  readonly target: Target;
  readonly scripts: Readonly<Record<string, string>>;
  readonly scriptName: string;
  /** What the script runs, with its references to other scripts followed. */
  readonly commands: readonly ScriptCommand[];
}

export interface ChildRunOptions {
  cwd: string;
  /** The child's complete environment. */
  env: Record<string, string>;
  /**
   * Kill the child and fail the file once it has run this long: from 1 to
   * 2147483647, or `Infinity` for no deadline, as when it is left out.
   */
  timeoutMs?: number;
  onStderrLine?: (line: string) => unknown;
  onStdoutLine?: (line: string) => unknown;
}

export interface ChildResult {
  code: number;
  signal?: string;
  error?: Error;
  pid?: number;
  stderr: string[];
}

/** What a runner and its units may use of the job they run in. */
export interface RunnerContext {
  readonly signal: AbortSignal;
  stdout(line: string): void;
  stderr(line: string): void;
  runChild(cmd: string, args: string[], options: ChildRunOptions): Promise<ChildResult>;
  /** For a runner that sizes something of its own, such as a process pool. */
  readonly scheduler: {
    /** The capacity of the worker's own queue. */
    readonly concurrency: number;
    /**
     * The weight of the granted subtasks running now, in the whole worker. They
     * bypass the queue, so a pool must allow this many files on top of
     * `concurrency`.
     */
    heldSubtaskWeight(): number;
  };
}

/** One schedulable piece of a package's tests. */
export interface TestUnit {
  /** An absolute path. */
  file: string;
  kind: string;
  weight?: number;
  subtaskWeight?: number;
  /**
   * Must settle soon after `ctx.signal` aborts: the worker waits for it before
   * it exits.
   */
  run(ctx: RunnerContext): Promise<FileResult>;
}

/**
 * Limits how many packages run a kind of test at once. A runner owns one, and
 * returns it with every plan. A package whose plans have several takes them in
 * one order for the whole worker, that of its `runners` when they were first
 * used.
 */
export interface PackageSlots {
  run<Result>(fn: () => Promise<Result>): Promise<Result>;
}

export interface PackagePlan {
  /**
   * The commands this plan runs. They must be the objects in `task.commands`,
   * not copies: that is how the worker tells which ones are covered.
   */
  commands: readonly ScriptCommand[];
  units: TestUnit[];
  /**
   * Called once, with the results of `units`, or with `[]` when the task failed
   * before any ran.
   */
  finish?(results: readonly FileResult[]): void | Promise<void>;
  /** Held from before the first unit runs until `finish` has settled. */
  slot?: PackageSlots;
}

export interface TestRunner {
  name: string;
  plan(
    task: TestTask,
    ctx: RunnerContext,
  ): PackagePlan | undefined | Promise<PackagePlan | undefined>;
  /** Gives memory back while no job runs. Runners are called in order. */
  purge?(): void | Promise<void>;
  /** Called before the worker exits, once the runners before it are done. */
  shutdown?(): void | Promise<void>;
}
