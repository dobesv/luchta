import type { FileCoverageData, Range } from 'istanbul-lib-coverage';
import type { NodeCoverageFile } from './NodeCoverageFile.ts';

const lineRange = (line: number, column = 0): Range => ({
  end: { column, line },
  start: { column, line },
});

// Istanbul merges functions and branches by location, and Node reports only
// their lines. Each one's column is its ordinal on its line, so that those
// sharing a line stay apart. Pairing them this way is approximate: V8 can
// report other branches from one run to the next, and omits a function nested
// in one that was never called, which shifts the ordinals of the functions
// after it on that line.
const ranges = (items: readonly { line: number }[]): Range[] => {
  const seen = new Map<number, number>();
  return items.map(({ line }) => {
    const ordinal = seen.get(line) ?? 0;
    seen.set(line, ordinal + 1);
    return lineRange(line, ordinal);
  });
};

// Node reports lines, not statements. One statement per line, blank lines
// included, matches what v8-to-istanbul produces for the same file.
export const nodeCoverageToIstanbul = (
  file: NodeCoverageFile,
): FileCoverageData => {
  const data: FileCoverageData = {
    b: {},
    branchMap: {},
    f: {},
    fnMap: {},
    path: file.path,
    s: {},
    statementMap: {},
  };
  file.lines.forEach(({ count, line }, index) => {
    data.statementMap[index] = lineRange(line);
    data.s[index] = count;
  });
  const functionRanges = ranges(file.functions);
  file.functions.forEach(({ count, line, name }, index) => {
    const loc = functionRanges[index]!;
    data.fnMap[index] = { decl: loc, line, loc, name };
    data.f[index] = count;
  });
  const branchRanges = ranges(file.branches);
  file.branches.forEach(({ count, line }, index) => {
    const loc = branchRanges[index]!;
    data.branchMap[index] = { line, loc, locations: [loc], type: 'branch' };
    data.b[index] = [count];
  });
  return data;
};
