import assert from 'node:assert/strict';
import test from 'node:test';
import libCoverage, { type FileCoverageData } from 'istanbul-lib-coverage';
import type { NodeCoverageFile } from './NodeCoverageFile.ts';
import { nodeCoverageToIstanbul } from './nodeCoverageToIstanbul.ts';

const { createCoverageMap } = libCoverage;

const file: NodeCoverageFile = {
  branches: [
    { count: 1, line: 2 },
    { count: 0, line: 4 },
  ],
  functions: [
    { count: 1, line: 1, name: 'used' },
    { count: 0, line: 5, name: 'unused' },
  ],
  lines: [1, 1, 1, 0, 0, 0].map((count, index) => ({ count, line: index + 1 })),
  path: '/repo/src/sum.ts',
};

// Report tools read coverage through istanbul, so the converted data is only
// right if istanbul reads it back the same way.
void test('istanbul reads back what node reported', () => {
  const coverage = createCoverageMap({
    [file.path]: nodeCoverageToIstanbul(file),
  }).fileCoverageFor(file.path);

  assert.deepEqual(coverage.getUncoveredLines(), ['4', '5', '6']);
  const summary = coverage.toSummary();
  assert.deepEqual(
    [summary.lines, summary.functions, summary.branches].map(
      ({ covered, total }) => [covered, total],
    ),
    [
      [3, 6],
      [1, 2],
      [1, 2],
    ],
  );
});

// Each test file's coverage is converted on its own and then merged, and
// istanbul tells functions and branches apart by location alone.
void test('functions and branches sharing a line stay apart when merged', () => {
  const chained: NodeCoverageFile = {
    branches: [
      { count: 1, line: 1 },
      { count: 0, line: 1 },
    ],
    functions: [
      { count: 1, line: 1, name: '' },
      { count: 0, line: 1, name: '' },
    ],
    lines: [{ count: 1, line: 1 }],
    path: '/repo/src/pick.ts',
  };
  const map = createCoverageMap({});
  map.merge({ [chained.path]: nodeCoverageToIstanbul(chained) });
  map.merge({ [chained.path]: nodeCoverageToIstanbul(chained) });

  const coverage = map.fileCoverageFor(chained.path);
  const summary = coverage.toSummary();
  assert.deepEqual(
    [summary.functions, summary.branches].map(({ covered, total }) => [
      covered,
      total,
    ]),
    [
      [1, 2],
      [1, 2],
    ],
  );
  const data = coverage.toJSON() as FileCoverageData;
  assert.deepEqual(Object.values(data.f), [2, 0]);
  assert.deepEqual(Object.values(data.b), [[2], [0]]);
});
