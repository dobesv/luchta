/**
 * The first release of each older Node line whose `fs.globSync` takes globs in
 * `exclude`, which is how the runner stays out of `node_modules`. Later lines
 * always had it. The package itself runs on any Node 22.
 */
const globExcludeSince = { 22: '22.14.0', 23: '23.7.0' } as const;

const minorOf = (version: string): number => Number(version.split('.')[1]);

export const hasGlobExclude = (version: string): boolean => {
  const major = Number.parseInt(version, 10);
  return major === 22 || major === 23
    ? minorOf(version) >= minorOf(globExcludeSince[major])
    : major > 23;
};

/** Throws when Node `version` can't run the node:test runner. */
export const requireGlobExclude = (version: string): void => {
  if (!hasGlobExclude(version)) {
    throw new Error(
      `nodeTestRunner needs Node ${globExcludeSince[22]} or later (${globExcludeSince[23]} or later for Node 23), and this is Node ${version}`,
    );
  }
};
