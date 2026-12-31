/** A piece of work waiting for capacity. */
export interface QueueTask<Result> {
  /** The sort of test this is, for traces and batching. */
  kind: string;
  /** How much of the queue's capacity it holds while it runs. */
  weight: number;
  /** How much weight it asks Luchta for when it runs as a subtask. */
  subtaskWeight: number;
  /** The unit's file, for traces and failure results. */
  label?: string;
  run(): Promise<Result>;
}
