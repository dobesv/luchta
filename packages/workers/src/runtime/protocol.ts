// Wire protocol for luchta resident workers. Shapes mirror
// crates/luchta-worker/src/lib.rs in this repository exactly (camelCase fields,
// type-tagged unions). All types are erasable.

export type LogStream = 'stdout' | 'stderr';

export interface WorkerRequest {
  id: string;
  command: string;
  cwd?: string | null;
  workspace?: string;
  env?: Record<string, string>;
  /** Whether the engine can consume transient absolute progress snapshots. */
  progress?: boolean;
  /**
   * The highest subtask protocol version the engine offers for this run. Absent
   * means subtasks aren't offered; wrappers that predate subtasks drop the
   * field, so the offer disappears.
   */
  subtasks?: number;
  inputs?: string[];
  outputs?: string[];
}

/**
 * The subtask protocol version this runtime speaks. Version 2 lets a worker
 * hold a run (`runHeld`, `runReady`, `resumeRun`); this runtime starts every
 * run at once, so it stays at version 1. The types cover both.
 */
const subtaskProtocolVersion = 1;

/** Whether `request` offers a subtask protocol version this runtime speaks. */
export const subtasksOffered = (request: WorkerRequest): boolean =>
  Number.isSafeInteger(request.subtasks) &&
  (request.subtasks ?? 0) >= subtaskProtocolVersion;

/** One unit of work a run announces to Luchta's weight budget. */
export interface SubtaskSpec {
  /** Unique within the run attempt. */
  key: string;
  weight: number;
}

/**
 * Luchta granted a subtask's weight. `weight` is the granted (possibly clamped)
 * weight, which caps how much concurrent work the worker may do for the key.
 */
export interface RunSubtask {
  /** The parent run's id. */
  id: string;
  key: string;
  weight: number;
  /**
   * Opaque token for this grant, a JSON integer up to 2^53-1 so it survives
   * JSON.parse exactly. `subtaskDone` must echo it.
   */
  grant: number;
}

export interface TaskProgress {
  /** Terminal items, including the skipped subset. */
  completed: number;
  skipped: number;
  running: number;
  pending: number;
}

export interface ResolveTask {
  id: string;
  name: string;
  command?: string;
  package: string;
  cwd?: string | null;
  scripts?: string[];
  mode?: 'run' | 'check';
  inputs?: string[];
}

export type WorkerMessage =
  | ({ type: 'run' } & WorkerRequest)
  | ({ type: 'runSubtask' } & RunSubtask)
  /** Version 2: the engine holds the run's weight again, so it may start. */
  | { type: 'resumeRun'; id: string }
  | ({ type: 'resolveTask' } & ResolveTask);

// ResolveResult is serde(transparent) over the tagged ResolveDecision in rust,
// so on the wire it is just the decision object.
export type ResolveResult =
  | { decision: 'accept' }
  | {
      decision: 'modify';
      command?: string;
      dependsOn?: string[];
      weight?: number;
      dependencies?: string[];
      /**
       * Replaces the task's inputs, so include the declared ones to keep them.
       * Added paths may start with `../` or go through `node_modules`: luchta
       * maps them to the workspace file they lead to, or drops them. They're
       * patterns, so escape glob characters in a literal file name.
       */
      inputs?: string[];
      toolVersion?: string;
    }
  | { decision: 'prune'; reason?: string }
  | { decision: 'reject'; message: string };

export type WorkerResponse =
  | { type: 'log'; id: string; stream: LogStream; line: string }
  | {
      type: 'report';
      id: string;
      filename: string;
      mimeType: string;
      content: string;
    }
  | ({ type: 'progress'; id: string } & TaskProgress)
  | {
      type: 'done';
      id: string;
      exitCode: number;
      outputs?: string[];
    }
  | { type: 'resolved'; id: string; result: ResolveResult }
  | {
      type: 'spawnSubtasks';
      id: string;
      version: number;
      subtasks: SubtaskSpec[];
    }
  | { type: 'subtaskDone'; id: string; key: string; grant: number }
  /** Version 2: the run can't start yet, so the engine may lend its weight. */
  | { type: 'runHeld'; id: string }
  /** Version 2: the held run can start once `resumeRun` arrives. */
  | { type: 'runReady'; id: string };

export const log = (
  id: string,
  stream: LogStream,
  line: string,
): WorkerResponse => ({ type: 'log', id, stream, line });

export const report = (
  id: string,
  filename: string,
  mimeType: string,
  content: string,
): WorkerResponse => ({ type: 'report', id, filename, mimeType, content });

export const progress = (
  id: string,
  snapshot: TaskProgress,
): WorkerResponse => ({ type: 'progress', id, ...snapshot });

export const done = (
  id: string,
  exitCode: number,
  outputs?: string[],
): WorkerResponse => {
  const response: WorkerResponse = { type: 'done', id, exitCode };
  if (outputs) {
    response.outputs = outputs;
  }
  return response;
};

export const resolved = (
  id: string,
  result: ResolveResult,
): WorkerResponse => ({
  type: 'resolved',
  id,
  result,
});

export const spawnSubtasks = (
  id: string,
  subtasks: readonly SubtaskSpec[],
): WorkerResponse => ({
  type: 'spawnSubtasks',
  id,
  version: subtaskProtocolVersion,
  subtasks: subtasks.map(({ key, weight }) => ({ key, weight })),
});

/** Settles `grant`, echoing its token. */
export const subtaskDone = ({
  id,
  key,
  grant,
}: RunSubtask): WorkerResponse => ({
  type: 'subtaskDone',
  id,
  key,
  grant,
});

export const accept = (): ResolveResult => ({ decision: 'accept' });

export const prune = (reason?: string): ResolveResult =>
  reason === undefined ? { decision: 'prune' } : { decision: 'prune', reason };

export const reject = (message: string): ResolveResult => ({
  decision: 'reject',
  message,
});

export const encodeResponse = (response: WorkerResponse): string =>
  JSON.stringify(response);

export const parseMessage = (line: string): WorkerMessage => {
  const value = JSON.parse(line) as WorkerMessage;
  if (value.type === 'resolveTask' && value.mode === undefined) {
    value.mode = 'run';
  }
  return value;
};
