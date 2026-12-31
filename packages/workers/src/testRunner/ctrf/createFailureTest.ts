import path from 'node:path';
import type { ChildResult, CtrfTest } from '../types.ts';

/**
 * Builds a whole-file CTRF failure when a child exits or crashes before its
 * runner captures a failed test result.
 */
export const createFailureTest = (file: string, result: ChildResult): CtrfTest => {
  const output = result.stderr.filter(Boolean).join('\n');
  const signal = result.signal ? `, signal ${result.signal}` : '';
  const exit = `Exited with code ${result.code}${signal}`;
  const message =
    result.error?.message || [exit, output].filter(Boolean).join('\n');
  return {
    name: path.basename(file),
    status: 'failed',
    message,
    trace: result.error?.stack || output || undefined,
  };
};
