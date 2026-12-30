/**
 * The weight Luchta has granted to the subtasks running in one worker. Granted
 * units bypass the local queue, so anything sizing itself by the queue's
 * concurrency, such as a process pool, must add this or it holds them back.
 */
export interface HeldWeight {
  /** Counts `weight` until the returned release is called. */
  hold(weight: number): () => void;
  held(): number;
}

export const createHeldWeight = (): HeldWeight => {
  let total = 0;
  return {
    hold(weight) {
      total += weight;
      let released = false;
      return () => {
        if (!released) {
          released = true;
          total -= weight;
        }
      };
    },
    held: () => total,
  };
};
