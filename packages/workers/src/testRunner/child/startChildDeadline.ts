export interface ChildDeadline {
  /** Whether the deadline passed and the child was ended for it. */
  exceeded: boolean;
  clear: () => void;
}

/** The longest delay a Node timer takes; it runs a longer one at once. */
const maxTimeoutMs = 2 ** 31 - 1;

/** Throws when `timeoutMs` is a delay that a Node timer would not wait for. */
export const checkTimeout = (timeoutMs = Infinity): void => {
  if (timeoutMs !== Infinity && !(timeoutMs >= 1 && timeoutMs <= maxTimeoutMs)) {
    throw new RangeError(
      `timeoutMs must be Infinity or a number from 1 to ${maxTimeoutMs}, got ${timeoutMs}`,
    );
  }
};

/**
 * Calls `terminate` on a child that outlives `timeoutMs`. A runner's own
 * timeout only covers what it is running, so a file that hangs before its first
 * test, or a child that ignores the signal, is this deadline's to end. No
 * `timeoutMs`, or `Infinity`, leaves the child to run as long as it likes.
 */
export function startChildDeadline(
  timeoutMs: number | undefined,
  terminate: () => void,
): ChildDeadline {
  const deadline: ChildDeadline = { exceeded: false, clear: () => {} };
  if (timeoutMs === undefined || timeoutMs === Infinity) {
    return deadline;
  }

  // Unref'd so a pending deadline cannot hold the worker open by itself.
  const timer = setTimeout(() => {
    deadline.exceeded = true;
    terminate();
  }, timeoutMs).unref();
  deadline.clear = () => clearTimeout(timer);

  return deadline;
}
