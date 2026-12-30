import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { sortTestUnits } from './sortTestUnits.ts';

test('starts large files first without losing unit information', () => {
  const directory = mkdtempSync(path.join(tmpdir(), 'luchta-test-order-'));
  try {
    const small = path.join(directory, 'a.test.ts');
    const large = path.join(directory, 'z.test.ts');
    writeFileSync(small, 'small');
    writeFileSync(large, 'large'.repeat(100));
    const units = [
      { file: small, kind: 'fast' },
      { file: large, kind: 'slow' },
      { file: large, kind: 'variant', theme: 'dark' },
    ];

    const sorted = sortTestUnits(units);

    assert.deepEqual(sorted, [units[1], units[2], units[0]]);
    assert.equal(units[0]?.file, small, 'does not mutate discovery results');
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('keeps missing files for the runner to report, preserving ties', () => {
  const units = [
    { file: '/missing/first.test.ts' },
    { file: '/missing/second.test.ts' },
  ];
  assert.deepEqual(sortTestUnits(units), units);
  assert.deepEqual(sortTestUnits([]), []);
});
