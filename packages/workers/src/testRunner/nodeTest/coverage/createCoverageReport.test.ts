import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import {
  mkdir,
  mkdtemp,
  readFile,
  rm,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test, { type TestContext } from 'node:test';
import type { CoverageMapData } from 'istanbul-lib-coverage';
import { createCoverageReport } from './createCoverageReport.ts';

const covering = (file: string, count = 1): CoverageMapData => ({
  [file]: {
    b: {},
    branchMap: {},
    f: {},
    fnMap: {},
    path: file,
    s: { 0: count },
    statementMap: {
      0: { end: { column: 1, line: 1 }, start: { column: 0, line: 1 } },
    },
  },
});

const packageDir = async (t: TestContext): Promise<string> => {
  const dir = await mkdtemp(path.join(tmpdir(), 'luchta-pkg-cov-'));
  t.after(() => rm(dir, { force: true, recursive: true }));
  return dir;
};

const written = async (directory: string) =>
  JSON.parse(
    await readFile(path.join(directory, 'coverage-final.json'), 'utf8'),
  ) as Record<string, { s: Record<string, number> }>;

const setUp = async (t: TestContext) => {
  const cwd = await packageDir(t);
  const out = path.join(cwd, 'out');
  const warnings: string[] = [];
  const warn = (message: string) => void warnings.push(message);
  const report = createCoverageReport(out, cwd);
  return { cwd, out, report, warn, warnings };
};

void test('merges every file run for a package into one report', async t => {
  // Each test file runs in its own child, so hits on a shared source add up.
  const { out, report, warn } = await setUp(t);
  report.record({ ...covering('/a.ts'), ...covering('/b.ts') });
  report.record(covering('/a.ts', 2));
  report.write(warn);

  const json = await written(out);
  assert.deepEqual(Object.keys(json).sort(), ['/a.ts', '/b.ts']);
  assert.equal(json['/a.ts']?.s[0], 3);
});

void test(
  'clears files an earlier run left in the coverage directory',
  async t => {
    // The directory can be a task output, so a leftover file would be cached and
    // reported as though this run produced it.
    const { out, report, warn } = await setUp(t);
    const stale = path.join(out, '123', 'old.json');
    await mkdir(path.dirname(stale), { recursive: true });
    await writeFile(stale, '{}');

    report.record(covering('/a.ts'));
    report.write(warn);

    assert.equal(existsSync(stale), false);
  },
);

void test('refuses to clear the package or a directory holding it', async t => {
  const { cwd, warn, warnings } = await setUp(t);
  const kept = path.join(cwd, 'kept.txt');
  await writeFile(kept, '');
  for (const directory of [cwd, path.dirname(cwd)]) {
    const report = createCoverageReport(directory, cwd);
    report.record(covering('/a.ts'));
    report.write(warn);
  }
  assert.equal(existsSync(kept), true);
  assert.equal(warnings.length, 2);
});

void test(
  'refuses a holder of a package whose name starts with dots',
  async t => {
    const { out: parent, warn, warnings } = await setUp(t);
    const cwd = path.join(parent, '..pkg');
    await mkdir(cwd, { recursive: true });
    const report = createCoverageReport(parent, cwd);
    report.record(covering('/a.ts'));
    report.write(warn);

    assert.equal(existsSync(cwd), true);
    assert.equal(warnings.length, 1);
  },
);

void test('refuses the package reached through a symlink', async t => {
  const { cwd: root, warn, warnings } = await setUp(t);
  const cwd = path.join(root, 'pkg');
  await mkdir(cwd);
  await writeFile(path.join(cwd, 'kept.txt'), '');
  const link = path.join(root, 'link');
  await symlink(root, link, 'junction');
  // Either side may be the one that goes through the link.
  const through = path.join(link, 'pkg');
  for (const [directory, from] of [
    [through, cwd],
    [cwd, through],
  ] as const) {
    const report = createCoverageReport(directory, from);
    report.record(covering('/a.ts'));
    report.write(warn);
  }

  assert.equal(existsSync(path.join(cwd, 'kept.txt')), true);
  assert.equal(warnings.length, 2);
});

void test('refuses a directory outside the package', async t => {
  const { cwd: root, warn, warnings } = await setUp(t);
  const cwd = path.join(root, 'pkg');
  const sibling = path.join(root, 'pkg-other');
  await mkdir(cwd);
  await mkdir(sibling);
  const kept = path.join(sibling, 'kept.txt');
  await writeFile(kept, '');
  await symlink(root, path.join(cwd, 'link'), 'junction');
  for (const directory of [sibling, path.join(cwd, 'link', 'pkg-other')]) {
    for (const recorded of [true, false]) {
      const report = createCoverageReport(directory, cwd);
      if (recorded) {
        report.record(covering('/a.ts'));
      }
      report.write(warn);
    }
  }

  assert.equal(existsSync(kept), true);
  assert.equal(existsSync(path.join(sibling, 'coverage-final.json')), false);
  assert.equal(warnings.length, 4);
  assert.match(warnings[0]!, /not inside the package/);
});

void test('removes an earlier report when nothing was recorded', async t => {
  const { out, report, warn, warnings } = await setUp(t);
  report.write(warn);
  assert.equal(existsSync(out), false);

  await mkdir(out);
  await writeFile(path.join(out, 'coverage-final.json'), '{}');
  report.write(warn);
  assert.equal(existsSync(out), false);
  assert.deepEqual(warnings, []);
});

void test(
  'shares nothing with another report of the same directory',
  async t => {
    const { cwd, out, report, warn } = await setUp(t);
    const other = createCoverageReport(out, cwd);
    report.record(covering('/a.ts'));
    other.record(covering('/b.ts'));

    report.write(warn);
    assert.deepEqual(Object.keys(await written(out)), ['/a.ts']);
    other.write(warn);
    assert.deepEqual(Object.keys(await written(out)), ['/b.ts']);
  },
);

void test('forgets what it has written', async t => {
  const { out, report, warn } = await setUp(t);
  report.record(covering('/first.ts'));
  report.write(warn);
  report.record(covering('/second.ts'));
  report.write(warn);

  assert.deepEqual(Object.keys(await written(out)), ['/second.ts']);
});

void test('a failed write warns once', async t => {
  const { cwd, warn, warnings } = await setUp(t);
  // A file where a parent directory should be makes the write fail.
  await writeFile(path.join(cwd, 'file'), '');
  const report = createCoverageReport(path.join(cwd, 'file', 'coverage'), cwd);

  report.record(covering('/a.ts'));
  report.write(warn);

  assert.equal(warnings.length, 1);
  assert.match(warnings[0]!, /Could not write node:test coverage/);
});
