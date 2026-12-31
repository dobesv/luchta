import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import type { FileResult } from '../types.ts';
import { buildCtrf } from './buildCtrf.ts';
import { ctrfTextLimit } from './truncateCtrfText.ts';

const period = { start: 1000, stop: 2000 };

void test('buildCtrf maps package results and bounds diagnostic text', () => {
  const longTrace = 'x'.repeat(ctrfTextLimit + 1000);
  const rootDir = path.join(path.sep, 'repo');
  const fileResults: FileResult[] = [
    {
      file: path.join(rootDir, 'packages/example/src/example.test.ts'),
      passed: false,
      durationMs: 25,
      tests: [
        { name: 'passes', status: 'passed', duration: 3 },
        {
          name: 'fails',
          status: 'failed',
          duration: 7,
          message: 'expected true',
          trace: longTrace,
        },
        { name: 'waits', status: 'skipped' },
      ],
    },
  ];

  const ctrf = buildCtrf(fileResults, rootDir, period);
  assert.deepEqual(ctrf.results.tool, { name: 'luchta-test-runner' });
  assert.deepEqual(ctrf.results.summary, {
    tests: 3,
    passed: 1,
    failed: 1,
    pending: 0,
    skipped: 1,
    other: 0,
    ...period,
  });
  assert.equal(ctrf.reportFormat, 'CTRF');
  assert.match(ctrf.specVersion, /^\d+\.\d+\.\d+$/);
  assert.equal(ctrf.results.tests[0]?.name, 'packages/example/src/example.test.ts › passes');
  assert.equal(ctrf.results.tests[1]?.status, 'failed');
  assert.equal(ctrf.results.tests[1]?.message, 'expected true');
  assert.equal(ctrf.results.tests[1]?.trace?.length, ctrfTextLimit);
  assert.equal(ctrf.results.tests[2]?.status, 'skipped');
});

void test('buildCtrf names files in any directory relative to the root', () => {
  const rootDir = path.join(path.sep, 'repo');
  const result = (file: string): FileResult => ({
    file: path.join(rootDir, file),
    passed: true,
    durationMs: 1,
    tests: [{ name: 'passes', status: 'passed' }],
  });
  const ctrf = buildCtrf([result('src/a.test.js'), result('test/b.test.js')], rootDir, period);
  assert.deepEqual(
    ctrf.results.tests.map((entry) => entry.name),
    ['src/a.test.js › passes', 'test/b.test.js › passes'],
  );
});

/** The report's tests for one file with `tests`. */
const reported = (tests: unknown[]) => {
  const results = [{ file: '/repo/a.test.js', passed: true, durationMs: 1, tests }];
  return buildCtrf(results as FileResult[], '/repo', period).results.tests;
};

void test('buildCtrf gives every test a duration in whole milliseconds', () => {
  const durations = [undefined, null, NaN, Infinity, -3, 0, 1.6];
  const tests = durations.map((duration) => ({ name: 'x', status: 'passed', duration }));
  assert.deepEqual(
    reported(tests).map(({ duration }) => duration),
    [0, 0, 0, 0, 0, 0, 2],
  );
});

void test('buildCtrf leaves no half of a surrogate pair', () => {
  const lone = /\p{Surrogate}/u;
  const [cut, half] = reported([
    { name: 'a \ud83d', status: 'failed', message: `x${'😀'.repeat(ctrfTextLimit)}` },
    { name: '😀', status: 'failed', message: 'y\ud83d', trace: '\ude00z' },
  ]);
  for (const text of [cut!.name, cut!.message, half!.message, half!.trace]) {
    assert.ok(text);
    assert.doesNotMatch(text, lone);
  }
  assert.ok(cut!.message!.startsWith('x😀'));
  assert.equal(half!.name, 'a.test.js › 😀');
});
