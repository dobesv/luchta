import assert from 'node:assert/strict';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { BoundedLineWriter } from './BoundedLineWriter.ts';

const truncated = (head: string, bytes: number): string =>
  `${head} [output line exceeded 65536 bytes; ${bytes} bytes omitted]`;

const collect = (onLine?: (line: string) => unknown) => {
  const lines: string[] = [];
  const writer = new BoundedLineWriter(line => lines.push(line), onLine);
  return { lines, writer };
};

void test('a line over the limit keeps its first 4096 bytes', () => {
  const { lines, writer } = collect();
  const line = Array.from({ length: 70_000 }, (_, i) => i % 10).join('');

  writer.push(line);
  writer.flush();

  assert.deepEqual(lines, [truncated(line.slice(0, 4096), 70_000 - 4096)]);
});

void test('the cut never splits a character', () => {
  const { lines, writer } = collect();
  // One byte of ASCII puts byte 4096 inside a four-byte character.
  const line = `a${'😀'.repeat(20_000)}`;

  writer.push(`${line}\n`);

  const head = `a${'😀'.repeat(1023)}`;
  assert.equal(Buffer.byteLength(head), 4093);
  assert.deepEqual(lines, [truncated(head, Buffer.byteLength(line) - 4093)]);
});

void test('a long line arriving in chunks is not accumulated', () => {
  const { lines, writer } = collect();
  const chunk = 'é'.repeat(500);
  let mostBuffered = 0;

  for (let i = 0; i < 200; i++) {
    writer.push(chunk);
    mostBuffered = Math.max(mostBuffered, writer.bufferedBytes);
  }

  assert.ok(mostBuffered <= 64 * 1024, `buffered ${mostBuffered} bytes`);
  assert.equal(writer.bufferedBytes, 4096);
  writer.push('tail\nnext line\n');
  assert.deepEqual(lines, [
    truncated('é'.repeat(2048), 200_000 + 4 - 4096),
    'next line',
  ]);
});

void test('each over-long line gets its own note', () => {
  const { lines, writer } = collect();

  writer.push(`${'a'.repeat(70_000)}\n${'b'.repeat(80_000)}`);
  writer.flush();

  assert.deepEqual(lines, [
    truncated('a'.repeat(4096), 70_000 - 4096),
    truncated('b'.repeat(4096), 80_000 - 4096),
  ]);
});

void test('an over-long line is not offered to onLine', () => {
  const offered: string[] = [];
  const { lines, writer } = collect(line => {
    offered.push(line);
    return true;
  });

  writer.push(`${'x'.repeat(70_000)}\nshort\n`);

  assert.deepEqual(offered, ['short']);
  assert.deepEqual(lines, [truncated('x'.repeat(4096), 70_000 - 4096)]);
});

void test('an over-long line writes nothing to the temp directory', async () => {
  const originalTmpdir = process.env.TMPDIR;
  const tempDir = await mkdtemp(path.join(tmpdir(), 'luchta-line-test-'));

  try {
    process.env.TMPDIR = tempDir;
    const { writer } = collect();

    writer.push('z'.repeat(70_000));
    assert.deepEqual(await readdir(tempDir), []);
    writer.flush();
    assert.deepEqual(await readdir(tempDir), []);
  } finally {
    if (originalTmpdir === undefined) {
      delete process.env.TMPDIR;
    } else {
      process.env.TMPDIR = originalTmpdir;
    }
    await rm(tempDir, { force: true, recursive: true });
  }
});

void test('line exactly at 64KB boundary is handled', () => {
  const lines: string[] = [];
  const writer = new BoundedLineWriter(line => lines.push(line));

  // Line exactly at 64KB
  const exactSize = 'x'.repeat(64 * 1024);

  assert.doesNotThrow(() => {
    writer.push(exactSize);
    writer.flush();
  });

  // Passed on whole: the limit itself is still allowed.
  assert.equal(lines.length, 1);
  assert.equal(lines[0], exactSize);
});

void test('onLine callback can suppress output', () => {
  const lines: string[] = [];
  let callbackCount = 0;
  const writer = new BoundedLineWriter(
    line => lines.push(line),
    line => {
      callbackCount++;
      return line === 'suppress me'; // Suppress this line
    },
  );

  writer.push('normal line\nsuppress me\nanother line');
  writer.flush();

  // Callback should have been called for each line
  assert.ok(callbackCount >= 2);

  // Only non-suppressed lines should be written
  assert.ok(lines.includes('normal line'));
  assert.ok(lines.includes('another line'));
  assert.ok(!lines.includes('suppress me'));
});
