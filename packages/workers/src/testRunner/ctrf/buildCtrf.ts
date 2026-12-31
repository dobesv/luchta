import path from 'node:path';
import type { CtrfTest, FileResult } from '../types.ts';
import { truncateCtrfText, wellFormed } from './truncateCtrfText.ts';

interface CtrfReportTest {
  name: string;
  status: CtrfTest['status'];
  duration: number;
  message?: string;
  trace?: string;
}

/** When the tests ran, in milliseconds since the epoch. */
export interface CtrfPeriod {
  start: number;
  stop: number;
}

/** Has every field that version 0.4.0 of the CTRF schema requires. */
export interface CtrfReport {
  reportFormat: 'CTRF';
  specVersion: string;
  results: {
    tool: { name: string };
    summary: {
      tests: number;
      passed: number;
      failed: number;
      pending: number;
      skipped: number;
      other: number;
    } & CtrfPeriod;
    tests: CtrfReportTest[];
  };
}

/** Whole milliseconds, as the schema wants; 0 when a runner gave no usable number. */
const wholeDuration = (duration: number | undefined): number =>
  Number.isFinite(duration) ? Math.max(0, Math.round(duration!)) : 0;

/** Test names start with their file's path relative to `rootDir`. */
export const buildCtrf = (
  fileResults: readonly FileResult[],
  rootDir: string,
  { start, stop }: CtrfPeriod,
): CtrfReport => {
  const tests = fileResults.flatMap((fileResult) => {
    const repoRelativeFile = path.relative(rootDir, fileResult.file);
    return fileResult.tests.map((test) => ({
      name: wellFormed(`${repoRelativeFile} › ${test.name}`),
      status: test.status,
      duration: wholeDuration(test.duration),
      message: truncateCtrfText(test.message),
      trace: truncateCtrfText(test.trace),
    }));
  });
  return {
    reportFormat: 'CTRF',
    specVersion: '0.4.0',
    results: {
      tool: { name: 'luchta-test-runner' },
      summary: {
        tests: tests.length,
        passed: tests.filter((test) => test.status === 'passed').length,
        failed: tests.filter((test) => test.status === 'failed').length,
        pending: 0,
        skipped: tests.filter((test) => test.status === 'skipped').length,
        other: 0,
        start,
        stop,
      },
      tests,
    },
  };
};
