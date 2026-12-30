import { spawnSubtasks, subtaskDone, type WorkerResponse } from './protocol.ts';
import type { SubtaskGrants } from './createSubtaskGrants.ts';
import type { JobSubtasks } from './worker.ts';

export default function createJobSubtasks(
  id: string,
  write: (response: WorkerResponse) => void,
  grants: SubtaskGrants,
): JobSubtasks {
  const announced = new Set<string>();
  // After the job's `done`, Luchta has already released its grants, so a
  // subtask frame then is at best a warning and at worst a protocol error.
  const writeWhileLive = (response: WorkerResponse): void => {
    if (grants.closed) {
      process.stderr.write(
        `luchta worker: dropping ${response.type} for ${id}, which already ended\n`,
      );
      return;
    }
    write(response);
  };
  return {
    spawn(subtasks) {
      // Luchta treats a repeated key as a protocol error and kills the whole
      // worker process, taking sibling jobs with it, so refuse it here instead.
      const keys = subtasks.map(subtask => subtask.key);
      const duplicate = keys.find(
        (key, index) => announced.has(key) || keys.indexOf(key) !== index,
      );
      if (duplicate !== undefined) {
        throw new Error(`Duplicate subtask key ${duplicate} for ${id}`);
      }
      for (const key of keys) {
        announced.add(key);
      }
      if (subtasks.length > 0) {
        writeWhileLive(spawnSubtasks(id, subtasks));
      }
    },
    onGrant(handler) {
      grants.subscribe(handler);
    },
    done(grant) {
      writeWhileLive(subtaskDone(grant));
    },
  };
}
