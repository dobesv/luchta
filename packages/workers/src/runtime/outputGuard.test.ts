import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createOutputGuard } from './outputGuard.ts';

void test('protocolWrite goes to the real stdout sink', () => {
  const out: string[] = [];
  const err: string[] = [];
  const guard = createOutputGuard(
    s => out.push(s),
    s => err.push(s),
  );
  guard.protocolWrite('{"type":"done"}\n');
  assert.deepEqual(out, ['{"type":"done"}\n']);
  assert.deepEqual(err, []);
});

void test('redirectGlobals routes stray process.stdout writes to the err sink', () => {
  const out: string[] = [];
  const err: string[] = [];
  const guard = createOutputGuard(
    s => out.push(s),
    s => err.push(s),
  );
  const originalOut = process.stdout.write.bind(process.stdout);
  const originalErr = process.stderr.write.bind(process.stderr);
  try {
    guard.redirectGlobals();
    process.stdout.write('stray\n');
    // eslint-disable-next-line no-console
    console.log('via console');
    assert.equal(out.length, 0, 'protocol stdout untouched by stray writes');
    assert.ok(err.join('').includes('stray'));
    assert.ok(err.join('').includes('via console'));
  } finally {
    process.stdout.write = originalOut;
    process.stderr.write = originalErr;
  }
});

void test('redirectGlobals also routes stray process.stderr writes to the err sink', () => {
  const out: string[] = [];
  const err: string[] = [];
  const guard = createOutputGuard(
    s => out.push(s),
    s => err.push(s),
  );
  const originalOut = process.stdout.write.bind(process.stdout);
  const originalErr = process.stderr.write.bind(process.stderr);
  try {
    guard.redirectGlobals();
    process.stderr.write('stray-err\n');
    assert.equal(out.length, 0, 'protocol stdout untouched');
    assert.ok(err.join('').includes('stray-err'));
  } finally {
    process.stdout.write = originalOut;
    process.stderr.write = originalErr;
  }
});
