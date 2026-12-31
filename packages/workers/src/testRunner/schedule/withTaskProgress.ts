import type { TaskProgress } from '../../runtime/protocol.ts';
import type { QueueTask } from './QueueTask.ts';

/** `tasks`, reporting a package's absolute progress as each starts and ends. */
export const withTaskProgress = <Result>(
  tasks: readonly QueueTask<Result>[],
  progress: (snapshot: TaskProgress) => void,
): QueueTask<Result>[] => {
  const snapshot: TaskProgress = {
    completed: 0,
    skipped: 0,
    running: 0,
    pending: tasks.length,
  };
  const emit = (): void => progress({ ...snapshot });
  emit();

  return tasks.map(task => ({
    ...task,
    run: async () => {
      snapshot.pending -= 1;
      snapshot.running += 1;
      emit();
      try {
        return await task.run();
      } finally {
        snapshot.completed += 1;
        snapshot.running -= 1;
        emit();
      }
    },
  }));
};
