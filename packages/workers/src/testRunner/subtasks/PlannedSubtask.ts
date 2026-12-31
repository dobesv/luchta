/** A subtask announced to Luchta and the units it runs once granted. */
export interface PlannedSubtask<Task> {
  key: string;
  weight: number;
  tasks: Task[];
}
