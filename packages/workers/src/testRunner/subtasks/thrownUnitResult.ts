import { createFailureTest } from '../ctrf/createFailureTest.ts';
import { toError } from '../errors.ts';
import type { FileResult } from '../types.ts';

/** A failed result for a unit whose runner threw instead of reporting. */
export const thrownUnitResult = (file: string, cause: unknown): FileResult => ({
  file,
  passed: false,
  tests: [createFailureTest(file, { code: 1, error: toError(cause), stderr: [] })],
  durationMs: 0,
});
