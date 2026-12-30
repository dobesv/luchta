import { existsSync } from 'node:fs';
import path from 'node:path';

/**
 * Walk up from `startDir` to the monorepo root — the nearest ancestor (or
 * `startDir` itself) containing a `yarn.lock`. Falls back to `startDir` when no
 * marker is found. Used to express SARIF locations as repo-relative paths.
 */
export const findRepoRoot = (startDir: string): string => {
  let current = startDir;
  for (;;) {
    if (existsSync(path.join(current, 'yarn.lock'))) {
      return current;
    }
    const parent = path.dirname(current);
    if (parent === current) {
      return startDir;
    }
    current = parent;
  }
};
