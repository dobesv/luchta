import assert from 'node:assert/strict';
import { existsSync, realpathSync } from 'node:fs';
import { writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { withNodeCoverage } from './withNodeCoverage.ts';

const prefix = '--test-reporter-destination=';

const destinationOf = (args: readonly string[]): string => {
  const destination = args.find(arg => arg.startsWith(prefix));
  assert.ok(destination);
  return destination.slice(prefix.length);
};

const covering = async (
  run: (args: string[]) => Promise<boolean>,
  signalAborted = false,
) => {
  const warnings: string[] = [];
  const records: unknown[] = [];
  let destination: string | undefined;
  const signal = signalAborted
    ? AbortSignal.abort()
    : new AbortController().signal;
  await withNodeCoverage(
    { cwd: '/repo/pkg-a', include: ['src/**'], exclude: ['**/*.test.*'] },
    { signal, stderr: message => warnings.push(message) },
    async args => {
      if (args.length > 0) {
        destination = destinationOf(args);
        assert.ok(args.includes('--experimental-test-coverage'));
        assert.ok(args.includes('--test-coverage-include=src/**'));
        assert.ok(args.includes('--test-coverage-exclude=**/*.test.*'));
      }
      return { passed: await run(args) };
    },
    data => records.push(data),
  );
  return { warnings, records, destination };
};

const assertRemoved = (destination: string | undefined): void => {
  assert.ok(destination);
  assert.equal(existsSync(path.dirname(destination)), false);
};

void test('records what the reporter wrote, then removes its directory', async () => {
  const file = {
    path: '/repo/pkg-a/src/sum.ts',
    lines: [],
    functions: [],
    branches: [],
  };
  const { records, warnings, destination } = await covering(async args => {
    await writeFile(destinationOf(args), JSON.stringify([file]));
    return true;
  });
  assert.equal(records.length, 1);
  assert.deepEqual(warnings, []);
  assertRemoved(destination);
});

void test('warns when the coverage file is unreadable', async () => {
  // A broken reporter would otherwise drop coverage from every run without
  // anyone noticing.
  const { warnings, destination } = await covering(async args => {
    await writeFile(destinationOf(args), 'not json');
    return false;
  });
  assert.equal(warnings.length, 1);
  assertRemoved(destination);
});

void test('warns when a passing file reported no coverage', async () => {
  const { warnings } = await covering(async args => {
    await writeFile(destinationOf(args), '');
    return true;
  });
  assert.equal(warnings.length, 1);
});

void test('stays quiet when a failed or killed child left no coverage', async () => {
  // The result already says so, and a warning would only repeat it.
  const missing = await covering(async () => false);
  const empty = await covering(async args => {
    await writeFile(destinationOf(args), '');
    return false;
  });
  const partial = await covering(async args => {
    await writeFile(destinationOf(args), '[{');
    return false;
  }, true);
  assert.deepEqual(
    [missing, empty, partial].flatMap(({ warnings }) => warnings),
    [],
  );
});

void test('removes its directory when the run throws', async () => {
  let destination: string | undefined;
  await assert.rejects(
    covering(async args => {
      destination = destinationOf(args);
      await writeFile(destination, '[]');
      throw new Error('broken');
    }),
    /broken/,
  );
  assertRemoved(destination);
});

void test('runs without coverage when the temp dir cannot be made', async t => {
  // A full disk must cost the coverage, not fail the test file.
  const previous = process.env.TMPDIR;
  t.after(() => {
    if (previous === undefined) {
      delete process.env.TMPDIR;
    } else {
      process.env.TMPDIR = previous;
    }
  });
  process.env.TMPDIR = path.join(import.meta.filename, 'missing');
  let received: string[] | undefined;
  const { warnings } = await covering(async args => {
    received = args;
    return true;
  });
  assert.deepEqual(received, []);
  assert.equal(warnings.length, 1);
});

void test('gives the child an absolute path when TMPDIR is relative', async t => {
  const previous = process.env.TMPDIR;
  const base = path.relative(process.cwd(), realpathSync(tmpdir()));
  t.after(() => {
    if (previous === undefined) {
      delete process.env.TMPDIR;
    } else {
      process.env.TMPDIR = previous;
    }
  });
  process.env.TMPDIR = base;
  const { destination } = await covering(async args => {
    await writeFile(destinationOf(args), '[]');
    return true;
  });
  assert.ok(destination && path.isAbsolute(destination), destination);
  assertRemoved(destination);
});
