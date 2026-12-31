import {
  mkdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import path from 'node:path';
import libCoverage, {
  type CoverageMap,
  type CoverageMapData,
} from 'istanbul-lib-coverage';

// istanbul-lib-coverage is CommonJS, so its functions come off the default export.
const { createCoverageMap } = libCoverage;

/** The coverage one plan collects, for one report. */
export interface CoverageReport {
  record(coverage: CoverageMapData): void;
  /**
   * Writes what was recorded and forgets it. When nothing was, it only removes
   * an earlier report.
   */
  write(warn: (message: string) => void): void;
}

/** `file` with the symlinks resolved in as much of it as exists. */
const realPath = (file: string): string => {
  try {
    return realpathSync(file);
  } catch {
    const parent = path.dirname(file);
    return parent === file
      ? file
      : path.join(realPath(parent), path.basename(file));
  }
};

/** Whether `directory` is below `cwd`. */
const isInside = (directory: string, cwd: string): boolean => {
  const relative = path.relative(realPath(cwd), realPath(directory));
  return (
    relative !== '' &&
    relative !== '..' &&
    !relative.startsWith(`..${path.sep}`) &&
    // Another drive on Windows.
    !path.isAbsolute(relative)
  );
};

const writeReport = (
  directory: string,
  cwd: string,
  map: CoverageMap | undefined,
): void => {
  // The directory is cleared, which must not take anything else with it.
  if (!isInside(directory, cwd)) {
    throw new Error(`${directory} is not inside the package`);
  }
  // It can be a task output, so a leftover file would be cached with this run.
  rmSync(directory, { force: true, recursive: true });
  if (!map) {
    return;
  }
  mkdirSync(directory, { recursive: true });
  writeFileSync(
    path.join(directory, 'coverage-final.json'),
    JSON.stringify(map.toJSON()),
  );
};

/** A report of the package in `cwd`, to be written to `directory`. */
export const createCoverageReport = (
  directory: string,
  cwd: string,
): CoverageReport => {
  let recorded: CoverageMap | undefined;
  return {
    record(coverage) {
      recorded ??= createCoverageMap({});
      recorded.merge(coverage);
    },
    write(warn) {
      const map = recorded;
      recorded = undefined;
      try {
        writeReport(directory, cwd, map);
      } catch (cause) {
        // Coverage is advisory. Losing it must not fail a passing task.
        const error = cause instanceof Error ? cause : new Error(String(cause));
        warn(`Could not write node:test coverage for ${cwd}: ${error.message}`);
      }
    },
  };
};
