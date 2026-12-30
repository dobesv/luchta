import type { JobSubtasks } from '../../runtime/worker.ts';

// planSubtasks keys subtasks by number, so this can't repeat one of theirs.
const yieldKey = 'yield-task-weight';

/**
 * Gives a run's own weight back to Luchta before the run has any files to
 * announce, and resolves once it is released. Luchta releases it on the first
 * announced subtask and grants weight 0 even when its budget is full, so a run
 * can wait for something else without holding capacity. Rejects if the worker
 * shuts down first. Call it at most once per run: subtask keys must be unique.
 */
export const yieldTaskWeight = async (
  subtasks: JobSubtasks,
  signal: AbortSignal,
): Promise<void> => {
  signal.throwIfAborted();
  await new Promise<void>((resolve, reject) => {
    const onAbort = (): void => reject(signal.reason as Error);
    signal.addEventListener('abort', onAbort, { once: true });
    subtasks.onGrant(grant => {
      // Nothing runs under any grant, so every weight goes straight back.
      subtasks.done(grant);
      if (grant.key === yieldKey) {
        signal.removeEventListener('abort', onAbort);
        resolve();
      }
    });
    try {
      subtasks.spawn([{ key: yieldKey, weight: 0 }]);
    } catch (error) {
      signal.removeEventListener('abort', onAbort);
      throw error;
    }
  });
};
