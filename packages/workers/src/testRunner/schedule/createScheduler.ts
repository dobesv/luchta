import { shutDownError } from '../errors.ts';
import type { Trace, TraceEvent } from './createTrace.ts';
import type { QueueTask } from './QueueTask.ts';

export interface EnqueueOptions<Result> {
  /** Aborting it fails the tasks that have not started. */
  signal: AbortSignal;
  /** The result of a task that threw, or that will never run. */
  failed(task: QueueTask<Result>, cause: unknown): Result;
}

export interface Scheduler {
  readonly concurrency: number;
  /** Queues one package's tasks; the promises are in the order of `tasks`. */
  enqueue<Result>(
    packageId: string,
    tasks: readonly QueueTask<Result>[],
    options: EnqueueOptions<Result>,
  ): Promise<Result>[];
}

interface PendingTask {
  readonly packageId: string;
  readonly kind: string;
  readonly label: string | undefined;
  /** The weight held while running: never more than the whole queue. */
  readonly weight: number;
  /** Runs the task and settles its promise. Never rejects. */
  start(): Promise<void>;
}

/**
 * A weighted queue that admits tasks while their weights fit in `concurrency`,
 * taking packages in turn.
 */
export const createScheduler = ({
  concurrency,
  trace,
}: {
  concurrency: number;
  trace: Trace;
}): Scheduler => {
  // The packages with queued tasks, the next to be served first.
  const packageIds: string[] = [];
  const packageQueues = new Map<string, PendingTask[]>();
  let inFlightWeight = 0;

  const traceTask = (event: TraceEvent['event'], task: PendingTask): void =>
    trace(task, {
      event,
      mode: 'local',
      package: task.packageId,
      file: task.label,
      kind: task.kind,
      weight: task.weight,
      capacity: concurrency,
      inFlightWeight,
    });

  const takeNextTask = (availableWeight: number): PendingTask | undefined => {
    const packageCount = packageIds.length;

    for (let checked = 0; checked < packageCount; checked += 1) {
      const packageId = packageIds.shift();
      if (packageId === undefined) {
        return undefined;
      }

      const packageQueue = packageQueues.get(packageId);
      if (!packageQueue || packageQueue.length === 0) {
        packageQueues.delete(packageId);
        continue;
      }

      // A queued heavy file must not leave spare capacity idle when a lighter
      // file from the same package could use it. Keep discovery/size priority
      // among files that fit, and keep rotating packages for fairness.
      const taskIndex = packageQueue.findIndex(
        task => task.weight <= availableWeight,
      );
      if (taskIndex !== -1) {
        const [task] = packageQueue.splice(taskIndex, 1);
        if (packageQueue.length > 0) {
          packageIds.push(packageId);
        } else {
          packageQueues.delete(packageId);
        }
        return task;
      }

      packageIds.push(packageId);
    }

    return undefined;
  };

  const dispatch = (): void => {
    while (packageIds.length > 0) {
      const task = takeNextTask(concurrency - inFlightWeight);
      if (!task) {
        return;
      }

      inFlightWeight += task.weight;
      traceTask('started', task);
      void task.start().then(() => {
        inFlightWeight -= task.weight;
        traceTask('finished', task);
        dispatch();
      });
    }
  };

  const queueFor = (packageId: string): PendingTask[] => {
    let packageQueue = packageQueues.get(packageId);
    if (!packageQueue) {
      packageQueue = [];
      packageQueues.set(packageId, packageQueue);
      packageIds.push(packageId);
    }
    return packageQueue;
  };

  const enqueue = <Result>(
    packageId: string,
    tasks: readonly QueueTask<Result>[],
    { signal, failed }: EnqueueOptions<Result>,
  ): Promise<Result>[] => {
    // This call's tasks that have not started, and how to fail each one.
    const waiting = new Map<PendingTask, (cause: unknown) => void>();
    const abort = (): void => {
      const cause = shutDownError();
      const packageQueue = packageQueues.get(packageId);
      if (packageQueue) {
        packageQueues.set(
          packageId,
          packageQueue.filter(task => !waiting.has(task)),
        );
      }
      for (const fail of waiting.values()) {
        fail(cause);
      }
      waiting.clear();
    };

    const promises = tasks.map(task => {
      const { promise, pending, fail } = createPendingTask(packageId, task, {
        concurrency,
        failed,
        started: () => {
          waiting.delete(pending);
          if (waiting.size === 0) {
            signal.removeEventListener('abort', abort);
          }
        },
      });
      waiting.set(pending, fail);
      return promise;
    });

    if (signal.aborted) {
      abort();
    } else if (waiting.size > 0) {
      signal.addEventListener('abort', abort, { once: true });
      for (const pending of waiting.keys()) {
        queueFor(packageId).push(pending);
        traceTask('eligible', pending);
      }
      dispatch();
    }
    return promises;
  };

  return { concurrency, enqueue };
};

/** A task as the queue holds it, with the promise its caller waits on. */
const createPendingTask = <Result>(
  packageId: string,
  task: QueueTask<Result>,
  {
    concurrency,
    failed,
    started,
  }: {
    concurrency: number;
    failed: EnqueueOptions<Result>['failed'];
    started: () => void;
  },
) => {
  let resolve!: (result: Result) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<Result>((settle, refuse) => {
    resolve = settle;
    reject = refuse;
  });
  const fail = (cause: unknown): void => {
    try {
      resolve(failed(task, cause));
    } catch (error) {
      reject(error);
    }
  };
  const pending: PendingTask = {
    packageId,
    kind: task.kind,
    label: task.label,
    weight: Math.min(task.weight, concurrency),
    start: async () => {
      started();
      // Not from inside the dispatch loop: `run` may enqueue or abort.
      await Promise.resolve();
      try {
        resolve(await task.run());
      } catch (cause) {
        fail(cause);
      }
    },
  };
  return { promise, pending, fail };
};
