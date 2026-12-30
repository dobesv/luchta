import { writeSync } from 'node:fs';
import { createInterface } from 'node:readline';
import v8 from 'node:v8';
import createSubtaskJobRegistry from './createSubtaskJobRegistry.ts';
import { createIdleManager } from './idleGc.ts';
import { createJobContext } from './jobContext.ts';
import { createProcessOutputGuard } from './outputGuard.ts';
import {
  accept,
  done,
  encodeResponse,
  log,
  parseMessage,
  reject,
  resolved,
  subtasksOffered,
  type WorkerMessage,
  type WorkerResponse,
} from './protocol.ts';
import type { RunResult, Worker } from './worker.ts';
import type { Readable } from 'node:stream';

export interface RunWorkerOptions {
  // Defaults to process.stdin.
  input?: Readable;
  // Defaults to the output guard's protocolWrite (real fd 1). Receives a fully
  // formed line including its trailing newline.
  writeLine?: (text: string) => void;
  // Idle window before purge + gc. Defaults to 5000ms. 0 disables the timer.
  idleMs?: number;
}

const defaultIdleMs = 5000;

// Heap usage at/above this fraction of the V8 heap limit (≈ the worker's
// --max-old-space-size) counts as memory pressure. Override via env.
const defaultHeapPressureFraction = 0.8;
const memoryBackpressureIntervalMs = 500;

const heapPressureFraction = (): number => {
  const raw = Number(process.env.LUCHTA_WORKER_HEAP_PRESSURE);
  return raw > 0 && raw < 1 ? raw : defaultHeapPressureFraction;
};

// True when live (old-space-dominated) heap usage is at/above the configured
// fraction of the V8 heap limit, i.e. we're close to an OOM.
const overHeapThreshold = (): boolean => {
  const { used_heap_size, heap_size_limit } = v8.getHeapStatistics();
  return used_heap_size / heap_size_limit >= heapPressureFraction();
};

const sleep = (ms: number): Promise<void> =>
  new Promise(resolve => setTimeout(resolve, ms));

const collectGarbage = (): void => {
  (globalThis as { gc?: () => void }).gc?.();
};

export interface Limiter {
  run<T>(task: () => Promise<T>): Promise<T>;
}

export interface LimiterOptions {
  /** Memory-pressure predicate (defaults to the V8 heap check). */
  overThreshold?: () => boolean;
  /** Reclaim memory when a job finishes under pressure (defaults to global.gc). */
  collectGarbage?: () => void;
  /** Sleep between pressure re-checks (defaults to setTimeout). */
  wait?: (ms: number) => Promise<void>;
  /** Re-check interval while under pressure. */
  intervalMs?: number;
}

// A FIFO concurrency limiter with heap-pressure backpressure. It runs up to
// `max` jobs at once, but before starting a queued job it checks heap usage:
// while we're over the threshold AND at least one job is already running, it
// sleeps and re-checks (the running-job guard guarantees one job always
// proceeds, so memory can be freed rather than the worker OOMing). When a job
// finishes over the threshold it runs GC to reclaim that job's memory before
// the next one is admitted.
export const createLimiter = (
  max: number,
  opts: LimiterOptions = {},
): Limiter => {
  const overThreshold = opts.overThreshold ?? overHeapThreshold;
  const reclaim = opts.collectGarbage ?? collectGarbage;
  const wait = opts.wait ?? sleep;
  const intervalMs = opts.intervalMs ?? memoryBackpressureIntervalMs;

  let running = 0;
  const queue: Array<() => void> = [];
  let pumping = false;

  const pump = async (): Promise<void> => {
    if (pumping) {
      return;
    }
    pumping = true;
    try {
      while (queue.length > 0 && running < max) {
        // Hold new jobs back under memory pressure — but only while something is
        // already running, otherwise we'd wait forever with nothing able to
        // free memory.
        while (running >= 1 && overThreshold()) {
          await wait(intervalMs);
        }
        if (running >= max) {
          break;
        }
        const task = queue.shift();
        if (!task) {
          break;
        }
        running += 1;
        task();
      }
    } finally {
      pumping = false;
    }
  };

  return {
    run<T>(task: () => Promise<T>): Promise<T> {
      return new Promise<T>((resolve, reject) => {
        queue.push(() => {
          task()
            .then(resolve, reject)
            .finally(() => {
              running -= 1;
              if (overThreshold()) {
                reclaim();
              }
              void pump();
            });
        });
        void pump();
      });
    },
  };
};

const errorDetail = (error: unknown): string =>
  error instanceof Error ? (error.stack ?? error.message) : String(error);

// Detected patterns are attached only on success; a failed or partial run
// must never rewrite the cache's input/output patterns.
const doneFor = (id: string, result: RunResult | number): WorkerResponse => {
  if (typeof result === 'number') {
    return done(id, result);
  }
  const exitCode = result.exitCode ?? 0;
  return exitCode === 0
    ? done(id, exitCode, result.outputs)
    : done(id, exitCode);
};

const makeHandlers = (
  worker: Worker,
  write: (r: WorkerResponse) => void,
  idle: ReturnType<typeof createIdleManager>,
  limiter: ReturnType<typeof createLimiter>,
  signal: AbortSignal,
) => {
  const subtaskJobs = createSubtaskJobRegistry();

  const handleRun = (
    message: Extract<WorkerMessage, { type: 'run' }>,
  ): Promise<void> => {
    const grants = subtaskJobs.register(message.id, subtasksOffered(message));
    return limiter.run(async () => {
      idle.jobStarted();
      const ctx = createJobContext(
        message.id,
        write,
        signal,
        message.progress ?? false,
        grants,
      );
      try {
        write(doneFor(message.id, (await worker.run(message, ctx)) ?? 0));
      } catch (error) {
        ctx.stderr(errorDetail(error));
        write(done(message.id, 1));
      } finally {
        subtaskJobs.release(message.id, grants);
        idle.jobFinished();
      }
    });
  };

  // Hand the job only the grant's fields, not the frame's type tag or any
  // fields a newer Luchta might add.
  const handleRunSubtask = ({
    id,
    key,
    weight,
    grant,
  }: Extract<WorkerMessage, { type: 'runSubtask' }>): void =>
    subtaskJobs.deliver({ id, key, weight, grant });

  const handleResolve = (
    message: Extract<WorkerMessage, { type: 'resolveTask' }>,
  ): void => {
    try {
      write(resolved(message.id, accept()));
    } catch (error) {
      const detail = errorDetail(error);
      write(log(message.id, 'stderr', detail));
      write(resolved(message.id, reject(`resolveTask failed: ${detail}`)));
    }
  };

  return { handleRun, handleRunSubtask, handleResolve };
};

const parseLine = (line: string): WorkerMessage | null => {
  try {
    return parseMessage(line);
  } catch (error) {
    process.stderr.write(`luchta worker: bad message: ${String(error)}\n`);
    return null;
  }
};

const drainLines = async (
  lines: AsyncIterable<string>,
  idle: ReturnType<typeof createIdleManager>,
  handlers: ReturnType<typeof makeHandlers>,
): Promise<Array<Promise<void>>> => {
  const inFlight: Array<Promise<void>> = [];
  for await (const line of lines) {
    if (line.trim() === '') {
      continue;
    }
    idle.touch();
    const message = parseLine(line);
    if (!message) {
      continue;
    }
    switch (message.type) {
      case 'run':
        inFlight.push(handlers.handleRun(message));
        break;
      case 'runSubtask':
        handlers.handleRunSubtask(message);
        break;
      case 'resolveTask':
        handlers.handleResolve(message);
        break;
      case 'resumeRun':
        // This runtime never sends runHeld, so no run is waiting for this.
        process.stderr.write(
          `luchta worker: ignoring resumeRun for ${message.id}: the run isn't held\n`,
        );
        break;
      default:
        process.stderr.write(
          `luchta worker: ignoring unknown message type ${JSON.stringify((message as { type?: unknown }).type)}\n`,
        );
    }
  }
  return inFlight;
};

const makeWriteLine = (
  options: RunWorkerOptions,
): {
  writeLine: (text: string) => void;
  guard: ReturnType<typeof createProcessOutputGuard> | undefined;
} => {
  const guard = options.writeLine ? undefined : createProcessOutputGuard();
  guard?.redirectGlobals();
  const writeLine =
    options.writeLine ?? ((text: string) => guard?.protocolWrite(text));
  return { writeLine, guard };
};

const makeIdle = (
  worker: Worker,
  idleMs: number,
): ReturnType<typeof createIdleManager> =>
  createIdleManager({
    idleMs,
    onIdle: async () => {
      await worker.purge?.();
      globalThis.gc?.();
    },
    // When a continuously-busy worker drains to zero in-flight jobs while over
    // the heap threshold, purge + GC right away (the idle timer would never
    // fire). Only at zero in-flight, so it can't disrupt a running job.
    shouldPurgeOnDrain: () => overHeapThreshold(),
  });

const maxConcurrencyLimit = (worker: Worker): number =>
  worker.maxConcurrency && worker.maxConcurrency > 0
    ? worker.maxConcurrency
    : Number.MAX_SAFE_INTEGER;

export const runWorker = async (
  worker: Worker,
  options: RunWorkerOptions = {},
): Promise<void> => {
  const { writeLine } = makeWriteLine(options);
  const write = (response: WorkerResponse): void => {
    writeLine(`${encodeResponse(response)}\n`);
  };

  const shutdown = new AbortController();
  const idle = makeIdle(worker, options.idleMs ?? defaultIdleMs);
  const limiter = createLimiter(maxConcurrencyLimit(worker));

  const handlers = makeHandlers(worker, write, idle, limiter, shutdown.signal);
  const input = options.input ?? process.stdin;

  const lines = createInterface({ input, crlfDelay: Infinity });

  const onSignal = (): void => {
    shutdown.abort();
    lines.close();
    (input as { destroy?: () => void }).destroy?.();
  };
  process.once('SIGTERM', onSignal);
  process.once('SIGINT', onSignal);

  const inFlight = await drainLines(lines, idle, handlers);
  shutdown.abort();
  await Promise.allSettled(inFlight);
  try {
    await worker.shutdown?.();
  } catch {
    // Shutdown failures must not prevent the worker drain path from completing.
  }
  process.removeListener('SIGTERM', onSignal);
  process.removeListener('SIGINT', onSignal);
  idle.stop();
};

export const runWorkerMain = (worker: Worker): void => {
  // Write fatals straight to the real fd 2 with fs.writeSync: the output guard
  // replaces process.stderr.write, and on an abrupt exit a buffered/redirected
  // write can be lost — so a crash would otherwise leave no diagnostic at all.
  const fatal = (label: string, error: unknown): void => {
    try {
      writeSync(2, `luchta worker ${label}: ${errorDetail(error)}\n`);
    } catch {
      // Nothing more we can do if even fd 2 is gone.
    }
    process.exit(1);
  };
  // Surface async errors that escape a job's own try/catch (limiter/idle/stdin
  // paths) instead of letting them exit the process silently.
  process.on('uncaughtException', error => fatal('uncaughtException', error));
  process.on('unhandledRejection', error => fatal('unhandledRejection', error));
  runWorker(worker).catch(error => fatal('fatal', error));
};
