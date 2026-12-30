import { globSync } from 'node:fs';
import path from 'node:path';

// What `node --test` runs when it is given no files. It looks for TypeScript
// only when it can strip types.
const defaultPattern = (typescript: boolean): string => {
  const extensions = ['js', 'mjs', 'cjs'];
  if (typescript) {
    extensions.push('ts', 'mts', 'cts');
  }
  return `**/{test,test/**/*,test-*,*[._-]test}.{${extensions.join(',')}}`;
};

// Node doesn't count braces: `{a,b}.js` only names two files. A class of one
// character, or one that doesn't end, is plain text to it.
const isGlob = (pattern: string): boolean =>
  /[*?]|[!+@]\(.*\)|\[[^\]/]+\]/.test(pattern.replace(/\[\\?.\]/g, ''));

/** `files` as absolute paths, sorted and without duplicates. */
export const absoluteFiles = (
  files: readonly string[],
  cwd: string,
): string[] =>
  [...new Set(files.map(file => path.resolve(cwd, file)))].sort();

export interface DiscoverOptions {
  cwd: string;
  /** Globs of paths to leave out. */
  exclude: readonly string[];
  /** Whether the default patterns include TypeScript files. */
  typescript: boolean;
}

/**
 * The files that `node --test <patterns>` would run in `cwd`. As with Node, a
 * directory that matches is itself an entry, not a place to search, and naming
 * only files that don't exist is an error.
 */
export const discoverFiles = (
  patterns: readonly string[],
  { cwd, exclude, typescript }: DiscoverOptions,
): string[] => {
  const globs = patterns.length > 0 ? patterns : [defaultPattern(typescript)];
  const files = globSync(globs, { cwd, exclude });
  if (files.length === 0 && !globs.some(isGlob)) {
    throw new Error(`Could not find '${patterns.join(', ')}' in ${cwd}`);
  }
  return absoluteFiles(files, cwd);
};
