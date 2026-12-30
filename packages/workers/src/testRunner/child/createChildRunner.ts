import {
  spawn,
  type ChildProcessByStdio,
  type SpawnOptionsWithStdioTuple,
  type StdioNull,
  type StdioPipe,
} from 'node:child_process';
import type { Readable } from 'node:stream';
import type { JobContext } from '../../runtime/worker.ts';
import { TestTaskError, toError } from '../errors.ts';
import type { ChildResult, ChildRunOptions } from '../types.ts';
import { BoundedLineWriter } from './BoundedLineWriter.ts';
import { boundedStderrWriter } from './boundedStderrWriter.ts';
import { checkTimeout, startChildDeadline } from './startChildDeadline.ts';
import { terminateChild } from './terminateChild.ts';
import { killProcessGroup } from './terminateProcessGroup.ts';

/** How long a child's pipes have to close once it has been killed. */
const drainMs = 500;

type ChildJob = Pick<JobContext, 'signal' | 'stdout' | 'stderr'>;

/** `spawn` as the runner calls it; tests stand in for failures it can't force. */
type SpawnChild = (
  cmd: string,
  args: string[],
  options: SpawnOptionsWithStdioTuple<StdioNull, StdioPipe, StdioPipe>,
) => ChildProcessByStdio<null, Readable, Readable>;

export interface ChildRunner {
  /**
   * Run one child in its own process group with exactly `options.env`. The
   * group is killed when the job's signal aborts, and what the child left of it
   * when the child exits. Failures come back in the result; the promise does not
   * reject.
   */
  runChild(
    job: ChildJob,
    cmd: string,
    args: string[],
    options: ChildRunOptions,
  ): Promise<ChildResult>;
  /** SIGTERM, then SIGKILL, every child this runner still has running. */
  terminateAll(): void;
}

const runTrackedChild = async (
  spawnChild: SpawnChild,
  running: Set<() => void>,
  job: ChildJob,
  cmd: string,
  args: string[],
  options: ChildRunOptions,
): Promise<ChildResult> => {
  const stderr: string[] = [];
  const env = { ...options.env };
  // Set by `node --test`; a child that inherits it reports to a parent test
  // runner that isn't there instead of printing its own results.
  delete env.NODE_TEST_CONTEXT;
  try {
    checkTimeout(options.timeoutMs);
    return await new Promise(resolve => {
      const child = spawnChild(cmd, args, {
        cwd: options.cwd,
        detached: process.platform !== 'win32',
        env,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      // Out of file descriptors, `spawn` returns a child with no pipes and
      // reports why on the next tick. Listen before touching anything else: an
      // unheard `error` takes the whole worker down.
      if (!child.stdout || !child.stderr) {
        child.on('error', error => {
          resolve({ code: 1, error, pid: child.pid, stderr });
        });
        return;
      }
      const { pid } = child;
      const stdout = new BoundedLineWriter(
        line => job.stdout(line),
        options.onStdoutLine,
      );
      const stderrWriter = boundedStderrWriter(
        line => job.stderr(line),
        stderr,
        options.onStderrLine,
      );
      // Once the result has been handed back, later output is dropped.
      let settled = false;
      let drain: NodeJS.Timeout | undefined;
      const settle = (result: Omit<ChildResult, 'pid' | 'stderr'>): void => {
        if (settled) {
          return;
        }
        running.delete(cancel);
        job.signal.removeEventListener('abort', cancel);
        deadline.clear();
        clearTimeout(drain);
        let { code, error } = result;
        for (const writer of [stdout, stderrWriter]) {
          try {
            writer.flush();
          } catch (cause) {
            code = 1;
            error ??= toError(cause);
          }
        }
        settled = true;
        child.stdout.destroy();
        child.stderr.destroy();
        resolve({ ...result, code, error, pid, stderr });
      };
      const settleEnded = (
        code: number | null,
        signal: NodeJS.Signals | null,
      ): void => {
        // A child that handles SIGTERM can still exit with 0.
        const error = cancelled
          ? new TestTaskError('Cancelled before it finished')
          : deadline.exceeded
            ? new Error(`Timed out after ${String(options.timeoutMs)}ms`)
            : undefined;
        settle({
          code: error ? 1 : (code ?? 1),
          error,
          signal: signal ?? undefined,
        });
      };

      const ended = new AbortController();
      let terminating = false;
      const terminate = (): void => {
        if (terminating) {
          return;
        }
        terminating = true;
        deadline.clear();
        void terminateChild(child, ended.signal).then(() => {
          if (settled) {
            return;
          }
          // A descendant in a process group of its own got no signal, and can
          // hold the pipes open for as long as it likes.
          drain = setTimeout(
            () => settleEnded(child.exitCode, child.signalCode),
            drainMs,
          );
        });
      };
      // Whether the job's end, not the deadline, is what ended the child.
      let cancelled = false;
      const cancel = (): void => {
        cancelled ||= !deadline.exceeded;
        terminate();
      };
      running.add(cancel);
      job.signal.addEventListener('abort', cancel, { once: true });
      const deadline = startChildDeadline(options.timeoutMs, terminate);
      if (job.signal.aborted) {
        cancel();
      }

      // `close` waits for both pipes to drain, so a broken or stalled pipe can
      // withhold it indefinitely. End the child rather than wait; one that
      // ignores SIGTERM still gets the group's SIGKILL.
      const failed = (error: Error): void => {
        terminate();
        settle({ code: 1, error });
      };
      // An error thrown in a stream's listener would take the worker down.
      const pushTo = (writer: BoundedLineWriter) => (chunk: string): void => {
        if (settled) {
          return;
        }
        try {
          writer.push(chunk);
        } catch (cause) {
          failed(toError(cause));
        }
      };
      child.stdout.setEncoding('utf8');
      child.stderr.setEncoding('utf8');
      child.stdout.on('data', pushTo(stdout));
      child.stderr.on('data', pushTo(stderrWriter));
      child.stdout.on('error', failed);
      child.stderr.on('error', failed);
      child.on('error', failed);
      child.on('exit', () => {
        // A process the child left in the background would outlive the task, and
        // hold back `close` if it has the child's output open. This is the last
        // signal to the group: once it is empty, its id can be another's.
        if (pid !== undefined && process.platform !== 'win32') {
          killProcessGroup(pid);
        }
        ended.abort();
      });
      child.on('close', settleEnded);
    });
  } catch (cause) {
    return { code: 1, error: toError(cause), stderr };
  }
};

export const createChildRunner = (
  spawnChild: SpawnChild = spawn,
): ChildRunner => {
  // How to end each child that is running.
  const running = new Set<() => void>();
  return {
    runChild: (job, cmd, args, options) =>
      runTrackedChild(spawnChild, running, job, cmd, args, options),
    terminateAll: () => {
      for (const terminate of running) {
        terminate();
      }
    },
  };
};
