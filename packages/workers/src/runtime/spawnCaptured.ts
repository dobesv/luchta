import { spawn } from 'node:child_process';
import { createLineSplitter } from './lineSplitter.ts';
import type { LogStream } from './protocol.ts';
import type { SpawnOpts } from './worker.ts';

export const spawnCaptured = (
  cmd: string,
  args: string[],
  onLine: (stream: LogStream, line: string) => void,
  opts: SpawnOpts = {},
): Promise<number> =>
  new Promise<number>((resolve, reject) => {
    const child = spawn(cmd, args, {
      cwd: opts.cwd,
      env: opts.env ? { ...process.env, ...opts.env } : process.env,
      // Own pipes for stdin/out/err: the child must NOT inherit the worker's
      // protocol stdin (fd 0), or a process in its tree could flip the shared
      // pipe to non-blocking and break the worker's next protocol read (EAGAIN).
      stdio: ['pipe', 'pipe', 'pipe'],
    });

    const stdoutSplitter = createLineSplitter(line => onLine('stdout', line));
    const stderrSplitter = createLineSplitter(line => onLine('stderr', line));
    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    child.stdout.on('data', (chunk: string) => stdoutSplitter.push(chunk));
    child.stderr.on('data', (chunk: string) => stderrSplitter.push(chunk));

    // Stream-level errors are NOT delivered to child.on('error'). Without these
    // handlers an EPIPE — e.g. the child exiting before draining stdin — surfaces
    // as an uncaughtException and takes down the whole worker. A stdin EPIPE is
    // benign (the 'close' handler still resolves with the exit code); a read
    // error on stdout/stderr is a real failure, so reject.
    child.stdin.on('error', () => {});
    child.stdout.on('error', reject);
    child.stderr.on('error', reject);

    if (opts.input !== undefined) {
      child.stdin.write(opts.input);
    }
    child.stdin.end();

    child.on('error', reject);
    child.on('close', code => {
      stdoutSplitter.flush();
      stderrSplitter.flush();
      resolve(code ?? 1);
    });
  });
