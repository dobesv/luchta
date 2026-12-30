import assert from 'node:assert/strict';
import path from 'node:path';
import test, { type TestContext } from 'node:test';
import { testPackage } from '../testing/workerHarness.ts';
import { discoverFiles } from './discoverFiles.ts';

// Globs a throwaway package holding `files`; answers with relative paths.
const discover = async (
  t: TestContext,
  files: string[],
  patterns: string[],
  { exclude = ['**/node_modules/**'], typescript = true } = {},
): Promise<string[]> => {
  const contents = Object.fromEntries(files.map(file => [file, '']));
  const cwd = await testPackage(t, 'node --test', contents);
  return discoverFiles(patterns, { cwd, exclude, typescript }).map(file => {
    assert.ok(path.isAbsolute(file), file);
    return path.relative(cwd, file).replaceAll(path.sep, '/');
  });
};

void test('returns sorted files once each, however many patterns match', async t => {
  const files = [
    'src/nested/b.test.ts',
    'src/a.test.ts',
    'src/c.unitTest.ts',
    'src/helper.ts',
  ];
  const patterns = ['src/**/*.test.ts', 'src/*.unitTest.ts', 'src/a.test.ts'];
  assert.deepEqual(await discover(t, files, patterns), [
    'src/a.test.ts',
    'src/c.unitTest.ts',
    'src/nested/b.test.ts',
  ]);
});

const defaultFiles = [
  'a-test.mjs',
  'a.test.cjs',
  'a_test.js',
  'src/a.test.ts',
  'test-a.js',
  'test.js',
  'test/deep/helper.js',
];

void test("no patterns means Node's default ones", async t => {
  const others = ['attest.js', 'a.test.jsx', 'src/index.js'];
  assert.deepEqual(
    await discover(t, [...defaultFiles, ...others], []),
    defaultFiles,
  );
});

void test('the default patterns leave out TypeScript that Node cannot run', async t => {
  assert.deepEqual(
    await discover(t, defaultFiles, [], { typescript: false }),
    defaultFiles.filter(file => !file.endsWith('.ts')),
  );
});

void test('skips node_modules at any depth, and what else is excluded', async t => {
  const files = [
    'src/a.test.ts',
    'dist/a.test.ts',
    'node_modules/dependency/a.test.ts',
    'src/node_modules/dependency/a.test.ts',
  ];
  assert.deepEqual(await discover(t, files, []), [
    'dist/a.test.ts',
    'src/a.test.ts',
  ]);
  const exclude = ['**/node_modules/**', 'dist/**'];
  assert.deepEqual(await discover(t, files, ['**/*.test.ts'], { exclude }), [
    'src/a.test.ts',
  ]);
});

void test('a directory is an entry of its own, as it is for Node', async t => {
  assert.deepEqual(await discover(t, ['test/a.test.js'], ['test']), ['test']);
});

void test('a missing file is an error; a glob that matches nothing is not', async t => {
  await assert.rejects(
    discover(t, [], ['missing.test.js']),
    /Could not find 'missing\.test\.js'/,
  );
  // What `node --test` exits with 1 for. Braces alone only name several files.
  for (const pattern of [
    '{a,b}.test.js',
    'gone[x].js',
    'gone[.js',
    'gone[].js',
    '[g]one.js',
    'gone@(.js',
    'gone[a/b].js',
    'gone[*].js',
  ]) {
    await assert.rejects(discover(t, [], [pattern]), /Could not find/, pattern);
  }
  // And with 0.
  for (const pattern of [
    'missing/*.test.js',
    'gone?.js',
    'gone[xy].js',
    'gone[!x].js',
    'gone[x][yz].js',
    '@(gone).js',
  ]) {
    assert.deepEqual(await discover(t, [], [pattern]), [], pattern);
  }
});
