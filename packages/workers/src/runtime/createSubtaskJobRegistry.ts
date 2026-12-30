import createSubtaskGrants, {
  type SubtaskGrants,
} from './createSubtaskGrants.ts';
import type { RunSubtask } from './protocol.ts';

/**
 * Live runs that were offered subtasks, keyed by parent id, so a `runSubtask`
 * grant reaches the job that owns it. A grant for an id with no live job is
 * dropped with a stderr note rather than answered.
 */
export interface SubtaskJobRegistry {
  /** Registers an offered run; returns undefined when not offered. */
  register(id: string, offered: boolean): SubtaskGrants | undefined;
  /**
   * Ends the run's subtask frames and forgets it, unless a later run with the
   * same id replaced it.
   */
  release(id: string, grants: SubtaskGrants | undefined): void;
  deliver(grant: RunSubtask): void;
}

export default function createSubtaskJobRegistry(): SubtaskJobRegistry {
  const live = new Map<string, SubtaskGrants>();
  return {
    register(id, offered) {
      if (!offered) {
        return undefined;
      }
      const grants = createSubtaskGrants();
      live.set(id, grants);
      return grants;
    },
    release(id, grants) {
      grants?.close();
      if (grants && live.get(id) === grants) {
        live.delete(id);
      }
    },
    deliver(grant) {
      const grants = live.get(grant.id);
      if (!grants) {
        process.stderr.write(
          `luchta worker: dropping runSubtask ${grant.key} grant ${grant.grant} for unknown run ${grant.id}\n`,
        );
        return;
      }
      grants.deliver(grant);
    },
  };
}
