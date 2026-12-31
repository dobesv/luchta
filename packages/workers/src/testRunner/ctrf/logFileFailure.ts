import path from 'node:path';
import { BoundedLineWriter } from '../child/BoundedLineWriter.ts';
import type { ChildResult, CtrfTest, RunnerContext } from '../types.ts';

/**
 * Emits human-readable file failure diagnostics to runner stderr: child exit
 * details, and failed test messages or traces. The child's own stderr is not
 * repeated: the child runner prints it as it comes.
 */
export const logFileFailure = (
  file: string,
  result: ChildResult,
  tests: readonly CtrfTest[],
  ctx: Pick<RunnerContext, 'stderr'>,
  rootDir: string,
): void => {
  if (
    result.code === 0 &&
    !result.error &&
    tests.every((test) => test.status !== 'failed')
  ) {
    return;
  }
  const signal = result.signal ? `, signal ${result.signal}` : '';
  const failedTests = tests.filter((test) => test.status === 'failed');
  const repoRelativeFile = path.relative(rootDir, file);
  const diagnostics = [
    `${repoRelativeFile}: child exited with code ${result.code}${signal}`,
    result.error?.stack ?? result.error?.message,
    ...failedTests.flatMap((test) => [test.message, test.trace]),
  ].filter((line): line is string => Boolean(line));
  const writer = new BoundedLineWriter((line) => ctx.stderr(line));
  writer.push(diagnostics.join('\n'));
  writer.flush();
};
