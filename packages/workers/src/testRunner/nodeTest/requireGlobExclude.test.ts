import assert from 'node:assert/strict';
import test from 'node:test';
import { hasGlobExclude, requireGlobExclude } from './requireGlobExclude.ts';

void test('knows which Node versions can exclude globs', () => {
  for (const version of ['20.19.0', '22.0.0', '22.13.1', '23.0.0', '23.6.1']) {
    assert.equal(hasGlobExclude(version), false, version);
  }
  for (const version of ['22.14.0', '22.20.1', '23.7.0', '24.0.0', '25.0.0-nightly']) {
    assert.equal(hasGlobExclude(version), true, version);
  }
});

void test('names the required and the running version', () => {
  assert.throws(
    () => requireGlobExclude('22.13.1'),
    /needs Node 22\.14\.0 or later \(23\.7\.0 or later for Node 23\), and this is Node 22\.13\.1/,
  );
  requireGlobExclude('22.14.0');
});
