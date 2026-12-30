import { PassThrough } from 'node:stream';
import { runWorker } from '../runWorker.ts';
import type { RunSubtask, WorkerResponse } from '../protocol.ts';
import type { Worker } from '../worker.ts';

export interface DriveSubtaskWorkerOptions {
  extraLines?: readonly string[];
  /** Grant every subtask at this weight instead of the requested one. */
  grantWeight?: number;
  /** The first grant token; later grants count up from it. Defaults to 1. */
  firstGrant?: number;
  /** Keys whose grant is held back until `releaseHeld` is called. */
  holdGrant?: (key: string) => boolean;
  onFrame?: (frame: WorkerResponse, releaseHeld: () => void) => void;
  /** Called as each `runSubtask` goes out. */
  onGrant?: (grant: RunSubtask) => void;
}

/**
 * Runs `worker` over an in-memory stdin, acting as Luchta: every announced
 * subtask is granted with a fresh grant token, at once unless `holdGrant`
 * holds it, and stdin closes once `runs` terminal `done` frames have arrived.
 * `extraLines` go out right after the run lines.
 */
export default async function driveSubtaskWorker(
  worker: Worker,
  runLines: readonly string[],
  options: DriveSubtaskWorkerOptions = {},
): Promise<WorkerResponse[]> {
  const input = new PassThrough();
  const frames: WorkerResponse[] = [];
  const held: RunSubtask[] = [];
  let remaining = runLines.length;
  let nextGrant = options.firstGrant ?? 1;
  const send = (grant: RunSubtask): void => {
    options.onGrant?.(grant);
    setImmediate(() =>
      input.write(`${JSON.stringify({ type: 'runSubtask', ...grant })}\n`),
    );
  };
  const releaseHeld = (): void => {
    for (const grant of held.splice(0, held.length)) {
      send(grant);
    }
  };
  const grantAll = (
    frame: Extract<WorkerResponse, { type: 'spawnSubtasks' }>,
  ) => {
    for (const { key, weight } of frame.subtasks) {
      const grant: RunSubtask = {
        id: frame.id,
        key,
        weight: options.grantWeight ?? weight,
        grant: nextGrant,
      };
      nextGrant += 1;
      if (options.holdGrant?.(key)) {
        held.push(grant);
      } else {
        send(grant);
      }
    }
  };
  const running = runWorker(worker, {
    input,
    idleMs: 0,
    writeLine: text => {
      const frame = JSON.parse(text.trim()) as WorkerResponse;
      frames.push(frame);
      if (frame.type === 'spawnSubtasks') {
        grantAll(frame);
      }
      options.onFrame?.(frame, releaseHeld);
      if (frame.type === 'done') {
        remaining -= 1;
        if (remaining === 0) {
          setImmediate(() => input.end());
        }
      }
    },
  });
  for (const line of [...runLines, ...(options.extraLines ?? [])]) {
    input.write(`${line}\n`);
  }
  await running;
  return frames;
}
