import type {
  LogStream,
  RunSubtask,
  SubtaskSpec,
  TaskProgress,
  WorkerRequest,
} from './protocol.ts';

export interface SpawnOpts {
  cwd?: string;
  env?: Record<string, string>;
  input?: string;
}

/**
 * Worker subtasks for one run (subtask protocol v1). Once a run spawns
 * subtasks it holds none of Luchta's weight itself: it must start each key's
 * work only after that key's grant arrives, keep that work within the granted
 * weight, call `done` with every grant it received once that grant's work has
 * settled, whatever its outcome, and only then return from `run`.
 */
export interface JobSubtasks {
  /** Announce subtasks; keys must be unique within the run. */
  spawn(subtasks: readonly SubtaskSpec[]): void;
  /** Receives each grant once; grants that arrived earlier are replayed. */
  onGrant(handler: (grant: RunSubtask) => void): void;
  /**
   * Report that a grant's work has settled, whatever its outcome. Sends
   * `subtaskDone` echoing the grant's token; dropped once the run has ended.
   */
  done(grant: RunSubtask): void;
}

export interface JobContext {
  readonly id: string;
  /** Aborted when the worker is shutting down (SIGTERM/SIGINT or stdin EOF). */
  readonly signal: AbortSignal;
  stdout(line: string): void;
  stderr(line: string): void;
  /** Emit a transient absolute progress snapshot when negotiated by Luchta. */
  progress(snapshot: TaskProgress): void;
  /**
   * Emit a structured report artifact (e.g. a SARIF file) for luchta to collect
   * and render. `filename` must be a bare basename; `mimeType` is the artifact's
   * media type (e.g. `application/sarif+json`).
   */
  report(filename: string, mimeType: string, content: string): void;
  spawn(cmd: string, args: string[], opts?: SpawnOpts): Promise<number>;
  /** Present only when Luchta offered subtasks for this run. */
  readonly subtasks?: JobSubtasks;
}

export interface RunResult {
  /** Process exit code; defaults to 0. */
  exitCode?: number;
  /** cwd-relative literal paths the run wrote. */
  outputs?: string[];
}

export interface Worker {
  run(req: WorkerRequest, ctx: JobContext): Promise<number | void | RunResult>;
  purge?(): void | Promise<void>;
  shutdown?(): void | Promise<void>;
  maxConcurrency?: number;
}

export type { LogStream };
