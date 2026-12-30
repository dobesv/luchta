import assert from 'node:assert/strict';
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { findRepoRoot } from './findRepoRoot.ts';

void test('finds the nearest ancestor containing yarn.lock', async () => {
  const root = await mkdtemp(path.join(tmpdir(), 'luchta-reporoot-'));
  await writeFile(path.join(root, 'yarn.lock'), '');
  const nested = path.join(root, 'packages', 'a', 'src');
  await mkdir(nested, { recursive: true });
  assert.equal(findRepoRoot(nested), root);
});

void test('falls back to startDir when no yarn.lock is found', async () => {
  const dir = await mkdtemp(path.join(tmpdir(), 'luchta-noroot-'));
  assert.equal(findRepoRoot(dir), dir);
});
