import type { QueueTask } from '../schedule/QueueTask.ts';
import type { PlannedSubtask } from './PlannedSubtask.ts';

/**
 * Groups units into subtasks, keeping their order.
 *
 * Up to `batchSize` consecutive units of one kind with a `subtaskWeight` of 1
 * share one subtask whose weight is the number of units. Heavier units are
 * always their own subtask. Keys are a sequence number, so units that repeat a
 * file path still get unique keys; plan all of a run's units in one call.
 */
export const planSubtasks = <Task extends QueueTask<unknown>>(
  tasks: readonly Task[],
  batchSize: number,
): PlannedSubtask<Task>[] => {
  const planned: PlannedSubtask<Task>[] = [];
  for (const task of tasks) {
    const weight = task.subtaskWeight;
    const last = planned.at(-1);
    if (
      weight === 1 &&
      last &&
      last.weight < batchSize &&
      // A batch of weight-1 units, not one heavier unit.
      last.weight === last.tasks.length &&
      last.tasks[0]?.kind === task.kind
    ) {
      last.tasks.push(task);
      last.weight += 1;
      continue;
    }
    planned.push({ key: String(planned.length), weight, tasks: [task] });
  }
  return planned;
};
