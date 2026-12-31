import { hasNoFailedTests } from '../ctrf/hasNoFailedTests.ts';
import { describeValue, TestTaskError } from '../errors.ts';
import type { FileResult } from '../types.ts';

const optional = (value: unknown, type: 'string' | 'number'): boolean =>
  value === undefined || value === null || typeof value === type;

const isTest = (value: unknown): boolean => {
  if (typeof value !== 'object' || value === null) {
    return false;
  }
  const { name, status, message, trace, duration } = value as Record<string, unknown>;
  return (
    typeof name === 'string' &&
    ['passed', 'failed', 'skipped'].includes(status as string) &&
    optional(message, 'string') &&
    optional(trace, 'string') &&
    optional(duration, 'number')
  );
};

/**
 * What a unit's `run` resolved to, if the report can be built from it. It has
 * not passed when a test in it failed, whatever `passed` says. Throws
 * otherwise: a runner in plain JavaScript can return anything, and one bad
 * result would cost the task the results of every other file.
 */
export const checkedResult = (value: unknown): FileResult => {
  if (typeof value !== 'object' || value === null) {
    throw new TestTaskError(
      `The unit's run resolved to ${describeValue(value)}, not a file result`,
    );
  }
  const { file, passed, tests } = value as Record<string, unknown>;
  const valid = {
    file: typeof file === 'string',
    passed: typeof passed === 'boolean',
    tests: Array.isArray(tests) && Array.from(tests).every(isTest),
  };
  for (const [field, ok] of Object.entries(valid)) {
    if (!ok) {
      throw new TestTaskError(
        `The unit's run resolved to a file result with a bad or missing \`${field}\``,
      );
    }
  }
  const result = value as FileResult;
  return result.passed && !hasNoFailedTests(result.tests)
    ? { ...result, passed: false }
    : result;
};
