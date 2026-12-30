import createJobSubtasks from './createJobSubtasks.ts';
import {
  log,
  progress as progressResponse,
  report,
  type LogStream,
  type WorkerResponse,
} from './protocol.ts';
import { spawnCaptured } from './spawnCaptured.ts';
import type { SubtaskGrants } from './createSubtaskGrants.ts';
import type { JobContext, SpawnOpts } from './worker.ts';

export const createJobContext = (
  id: string,
  write: (response: WorkerResponse) => void,
  signal: AbortSignal,
  progressEnabled = false,
  subtaskGrants?: SubtaskGrants,
): JobContext => ({
  id,
  signal,
  subtasks: subtaskGrants && createJobSubtasks(id, write, subtaskGrants),
  stdout(line: string): void {
    write(log(id, 'stdout', line));
  },
  stderr(line: string): void {
    write(log(id, 'stderr', line));
  },
  progress(snapshot): void {
    if (progressEnabled) {
      write(progressResponse(id, snapshot));
    }
  },
  report(filename: string, mimeType: string, content: string): void {
    write(report(id, filename, mimeType, content));
  },
  spawn(cmd: string, args: string[], opts?: SpawnOpts): Promise<number> {
    return spawnCaptured(
      cmd,
      args,
      (stream: LogStream, line: string) => write(log(id, stream, line)),
      opts,
    );
  },
});
