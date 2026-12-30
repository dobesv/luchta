import type { RunSubtask } from './protocol.ts';

/**
 * Carries `runSubtask` grants from the stdin reader to the job that owns the
 * parent id. Grants that arrive before the job subscribes are kept and handed
 * over on subscribe, so a job can spawn before it registers its handler.
 * `close` marks the job as ended; its subtask frames are dropped after that.
 */
export interface SubtaskGrants {
  deliver(grant: RunSubtask): void;
  subscribe(handler: (grant: RunSubtask) => void): void;
  close(): void;
  readonly closed: boolean;
}

export default function createSubtaskGrants(): SubtaskGrants {
  const buffered: RunSubtask[] = [];
  let current: ((grant: RunSubtask) => void) | undefined;
  let closed = false;
  return {
    deliver(grant) {
      if (current) {
        current(grant);
      } else {
        buffered.push(grant);
      }
    },
    subscribe(handler) {
      current = handler;
      for (const grant of buffered.splice(0, buffered.length)) {
        handler(grant);
      }
    },
    close() {
      closed = true;
    },
    get closed() {
      return closed;
    },
  };
}
