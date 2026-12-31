import type { CtrfTest } from '../types.ts';

export const hasNoFailedTests = (tests: readonly CtrfTest[]): boolean => {
  return tests.every((test) => test.status !== 'failed');
};
