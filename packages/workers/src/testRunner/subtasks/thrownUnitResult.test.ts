import assert from 'node:assert/strict';
import { test } from 'node:test';
import { thrownUnitResult } from './thrownUnitResult.ts';

test('a thrown unit is a failed file with one failed test', () => {
  const result = thrownUnitResult('src/a.test.ts', new Error('boom'));
  assert.equal(result.file, 'src/a.test.ts');
  assert.equal(result.passed, false);
  assert.equal(result.durationMs, 0);
  assert.equal(result.tests.length, 1);
  assert.equal(result.tests[0]?.name, 'a.test.ts');
  assert.equal(result.tests[0]?.status, 'failed');
  assert.equal(result.tests[0]?.message, 'boom');
  assert.match(result.tests[0]?.trace ?? '', /boom/);
});

test('a cause that is not an Error is reported as its text', () => {
  const result = thrownUnitResult('a.test.ts', 'no luck');
  assert.equal(result.tests[0]?.message, 'no luck');
});

test('a cause that has no text of its own is still reported', () => {
  const result = thrownUnitResult('a.test.ts', Object.create(null));
  assert.equal(result.tests[0]?.message, '[Object: null prototype] {}');
});
