import path from 'node:path';
import { relativizeTestText } from '../ctrf/relativizeTestText.ts';
import type { CtrfTest } from '../types.ts';
import { ranMarker } from './nodeTestReporter.ts';
import { parseNodeTestLine } from './parseNodeTestLine.ts';

export interface NodeTestResults {
  /** Whether Node has started the file, which not every option lets it. */
  ran: boolean;
  /** Where results are added. */
  tests: CtrfTest[];
  /** Where those that only quote the child's stderr are added as well. */
  quoting: Set<CtrfTest>;
}

export interface NodeTestSource {
  /** The start of every line of the reporter's own. */
  token: string;
  file: string;
  rootDir: string;
}

/** Collects a result line. Returns false for output that should pass through. */
export const handleNodeTestLine = (
  line: string,
  { token, file, rootDir }: NodeTestSource,
  results: NodeTestResults,
): boolean => {
  if (line === `${token}${ranMarker}`) {
    results.ran = true;
    return true;
  }
  const result = parseNodeTestLine(line, token);
  if (!result) {
    return false;
  }
  const { quotesStderr, ...test } = result;
  const reported: CtrfTest = {
    ...test,
    // Node reports a file that has no tests, or that fails outside them, under
    // the path it was given.
    name: test.name === file ? path.basename(file) : test.name,
    message: relativizeTestText(test.message, rootDir),
    trace: relativizeTestText(test.trace, rootDir),
  };
  results.tests.push(reported);
  if (quotesStderr) {
    results.quoting.add(reported);
  }
  return true;
};
