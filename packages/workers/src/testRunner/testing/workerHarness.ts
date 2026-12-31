import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import type { TestContext } from 'node:test';
import createSubtaskGrants from '../../runtime/createSubtaskGrants.ts';
import { createJobContext } from '../../runtime/jobContext.ts';
import type {
  RunSubtask,
  SubtaskSpec,
  WorkerRequest,
  WorkerResponse,
} from '../../runtime/protocol.ts';
import type { JobContext } from '../../runtime/worker.ts';
import type {
  FileResult,
  PackagePlan,
  RunnerContext,
  TestRunner,
  TestTask,
  TestUnit,
} from '../types.ts';
import { recordingContext } from '../createRunnerTestContext.ts';

// Helpers for the worker's tests. The package build leaves this folder out.

/** A regression can leave a run pending forever; fail instead of hanging. */
export const bounded = { timeout: 10_000 };

export const deferred = () => {
  let resolve!: () => void;
  const promise = new Promise<void>(settle => {
    resolve = settle;
  });
  return { promise, resolve };
};

export const waitUntil = async (condition: () => boolean): Promise<void> => {
  while (!condition()) {
    await new Promise(resolve => setImmediate(resolve));
  }
};

/** A temporary package whose `test` script is `script`. */
export const testPackage = async (
  t: TestContext,
  script: string,
  files: Record<string, string> = {},
): Promise<string> => {
  const cwd = await mkdtemp(path.join(tmpdir(), 'luchta-test-worker-'));
  t.after(() => rm(cwd, { recursive: true, force: true }));
  const manifest = JSON.stringify({ scripts: { test: script } });
  await writeFile(path.join(cwd, 'package.json'), manifest);
  for (const [name, content] of Object.entries(files)) {
    const file = path.join(cwd, name);
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, content);
  }
  return cwd;
};

export const testRequest = (cwd: string, id = 'pkg#test'): WorkerRequest => ({
  id,
  command: 'test',
  cwd,
});

export const fileResult = (file: string, passed = true): FileResult => ({
  file,
  passed,
  tests: [{ name: 'works', status: passed ? 'passed' : 'failed' }],
  durationMs: 1,
});

/** A unit that passes, unless `overrides` says otherwise. */
export const testUnit = (
  file: string,
  overrides: Partial<TestUnit> = {},
): TestUnit => ({
  file,
  kind: 'fake',
  run: async () => fileResult(file),
  ...overrides,
});

/** A runner that covers the commands whose first word is `program`. */
export const fakeRunner = (
  program: string,
  units: readonly TestUnit[] | ((task: TestTask) => readonly TestUnit[]),
  plan: Partial<PackagePlan> = {},
): TestRunner => ({
  name: `${program}-runner`,
  plan: task => {
    const commands = task.commands.filter(({ words }) => words[0] === program);
    return commands.length === 0
      ? undefined
      : {
          commands,
          units: [...(typeof units === 'function' ? units(task) : units)],
          ...plan,
        };
  },
});

export interface FakeJob {
  ctx: JobContext;
  frames: WorkerResponse[];
  abort(): void;
  stderr(): string;
  report(): { results: { summary: Record<string, number>; tests: unknown[] } };
  announced(): SubtaskSpec[];
  /** Grants `key` at `weight`, as Luchta does. */
  grant(key: string, weight?: number): RunSubtask;
}

/** A job as the runtime makes it, with a subtask offer when `subtasks`. */
export const fakeJob = ({ subtasks = false } = {}): FakeJob => {
  const frames: WorkerResponse[] = [];
  const controller = new AbortController();
  const grants = createSubtaskGrants();
  let nextGrant = 1;
  return {
    frames,
    ctx: createJobContext(
      'pkg#test',
      frame => frames.push(frame),
      controller.signal,
      true,
      subtasks ? grants : undefined,
    ),
    abort: () => controller.abort(),
    stderr: () =>
      frames
        .flatMap(frame =>
          frame.type === 'log' && frame.stream === 'stderr' ? [frame.line] : [],
        )
        .join('\n'),
    report: () => {
      const reports = frames.filter(frame => frame.type === 'report');
      if (reports.length !== 1) {
        throw new Error(`Expected one report, got ${reports.length}`);
      }
      return JSON.parse(reports[0]!.content);
    },
    announced: () =>
      frames.flatMap(frame =>
        frame.type === 'spawnSubtasks' ? frame.subtasks : [],
      ),
    grant: (key, weight = 1) => {
      const grant = { id: 'pkg#test', key, weight, grant: nextGrant };
      nextGrant += 1;
      grants.deliver(grant);
      return grant;
    },
  };
};

export interface FakeContext {
  ctx: RunnerContext;
  /** The lines printed so far. */
  stdout: string[];
  stderr: string[];
  abort(): void;
}

/** What a runner gets from the worker, with a real child runner behind it. */
export const fakeContext = (): FakeContext => {
  const controller = new AbortController();
  return {
    ...recordingContext(controller.signal, 1),
    abort: () => controller.abort(),
  };
};
