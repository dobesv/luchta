import { BoundedLineWriter } from './BoundedLineWriter.ts';

/** Collects the last 20 stderr lines a child's own parser left unhandled. */
export const boundedStderrWriter = (
  write: (line: string) => void,
  stderr: string[],
  onStderrLine?: (line: string) => unknown,
): BoundedLineWriter =>
  new BoundedLineWriter(line => {
    stderr.push(line);
    if (stderr.length > 20) {
      stderr.shift();
    }
    write(line);
  }, onStderrLine);
