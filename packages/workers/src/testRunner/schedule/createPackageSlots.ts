import { createLimiter } from '../../runtime/runWorker.ts';
import type { JobSubtasks } from '../../runtime/worker.ts';
import { yieldTaskWeight } from '../subtasks/yieldTaskWeight.ts';
import type { PackageSlots } from '../types.ts';
import { checkPositiveInteger } from './readPositiveInteger.ts';

/**
 * Slots for at most `limit` packages at once, taken in the order asked for.
 * Throws when `limit` isn't a positive integer.
 */
export const createPackageSlots = (limit: number): PackageSlots => {
  const limiter = createLimiter(checkPositiveInteger('limit', limit));
  // `async`, because the limiter never frees the slot of one that throws.
  return { run: fn => limiter.run(async () => fn()) };
};

/** Puts slots in the order in which every package must take them. */
export type SlotOrder = (slots: readonly PackageSlots[]) => PackageSlots[];

/**
 * An order for all the packages of one worker: that in which it first saw each
 * slot. Two packages that took the same slots in different orders could each
 * hold what the other waits for.
 */
export const createSlotOrder = (): SlotOrder => {
  const ranks = new WeakMap<PackageSlots, number>();
  let seen = 0;
  return slots => {
    for (const slot of slots) {
      if (!ranks.has(slot)) {
        ranks.set(slot, seen);
        seen += 1;
      }
    }
    // Plans may share a slot, and waiting for one the package already holds
    // would never end.
    return [...new Set(slots)].sort(
      (left, right) => ranks.get(left)! - ranks.get(right)!,
    );
  };
};

/**
 * Runs a package's tests once one of `slots` is free. `run` must close
 * everything it opened before it settles.
 *
 * With `subtasks`, the run gives its weight back to Luchta before waiting.
 * Otherwise enough waiting packages to fill Luchta's budget would deadlock: the
 * open ones couldn't get weight for their files, so no slot would ever free.
 */
export const withPackageSlot = async <Result>(
  job: { signal: AbortSignal },
  slots: PackageSlots,
  subtasks: JobSubtasks | undefined,
  run: () => Promise<Result>,
): Promise<Result> => {
  if (subtasks) {
    await yieldTaskWeight(subtasks, job.signal);
  }
  return slots.run(async () => {
    job.signal.throwIfAborted();
    return run();
  });
};
