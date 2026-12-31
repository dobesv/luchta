import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import type { CoverageMapData } from 'istanbul-lib-coverage';
import type { RunnerContext } from '../../types.ts';
import type { NodeCoverageFile } from './NodeCoverageFile.ts';
import { nodeCoverageReporter } from './nodeCoverageReporter.ts';
import { nodeCoverageToIstanbul } from './nodeCoverageToIstanbul.ts';

export interface NodeCoverageRun {
  cwd: string;
  /** Globs of the files to report. Empty leaves Node's default. */
  include: readonly string[];
  /** Globs of the files to leave out. Empty leaves Node's default. */
  exclude: readonly string[];
}

type Job = Pick<RunnerContext, 'signal' | 'stderr'>;

// Node pairs each reporter with the destination at the same position, so these
// must follow the result reporter and its destination.
const coverageArgs = (
  { include, exclude }: NodeCoverageRun,
  destination: string,
): string[] => [
  `--test-reporter=${nodeCoverageReporter}`,
  `--test-reporter-destination=${destination}`,
  '--experimental-test-coverage',
  ...include.map(glob => `--test-coverage-include=${glob}`),
  ...exclude.map(glob => `--test-coverage-exclude=${glob}`),
];

/** What the reporter wrote, or `undefined` when nothing is worth reading. */
const readReport = async (
  file: string,
  passed: boolean,
): Promise<CoverageMapData | undefined> => {
  let text: string;
  try {
    text = await readFile(file, 'utf8');
  } catch (cause) {
    if ((cause as NodeJS.ErrnoException).code === 'ENOENT' && !passed) {
      return undefined;
    }
    throw cause;
  }
  // Node creates the file as it starts, so a killed child leaves it empty.
  if (!text && !passed) {
    return undefined;
  }
  const files = JSON.parse(text) as NodeCoverageFile[];
  return Object.fromEntries(
    files.map(entry => [entry.path, nodeCoverageToIstanbul(entry)]),
  );
};

/**
 * Calls `run` with the arguments that make its child report coverage, then
 * hands what the child reported to `record`. A child that failed may have left
 * none, which its result already explains. Anything else that goes missing
 * means coverage silently stopped working, so it is warned about.
 */
export const withNodeCoverage = async <Result extends { passed: boolean }>(
  coverage: NodeCoverageRun,
  job: Job,
  run: (args: string[]) => Promise<Result>,
  record: (data: CoverageMapData) => void,
): Promise<Result> => {
  const warn = (action: string, cause: unknown): void =>
    job.stderr(
      `Could not ${action} node:test coverage in ${coverage.cwd}: ${String(cause)}`,
    );
  let directory: string;
  try {
    // The child resolves a relative path from another directory.
    directory = await mkdtemp(path.resolve(tmpdir(), 'luchta-node-coverage-'));
  } catch (cause) {
    // Coverage is advisory, so the tests still run, just without it.
    warn('set up', cause);
    return run([]);
  }
  const destination = path.join(directory, 'coverage.json');
  try {
    const result = await run(coverageArgs(coverage, destination));
    try {
      const data = await readReport(destination, result.passed);
      if (data) {
        record(data);
      }
    } catch (cause) {
      // A child killed by the job's end can leave half a report.
      if (!job.signal.aborted) {
        warn('read', cause);
      }
    }
    return result;
  } finally {
    await rm(directory, { force: true, recursive: true }).catch(cause =>
      warn('clean up', cause),
    );
  }
};
