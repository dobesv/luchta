import assert from 'node:assert/strict';
import os from 'node:os';
import { test } from 'node:test';
import { defaultTestConcurrency } from '../schedule/defaultTestConcurrency.ts';
import { workerSettings } from './workerSettings.ts';

test('an empty environment and no options give the defaults', () => {
  assert.deepEqual(workerSettings({ runners: [], env: {} }), {
    concurrency: defaultTestConcurrency(os.cpus().length, os.totalmem()),
    subtasks: true,
    subtaskBatch: 1,
    tracePath: undefined,
    unrecognized: 'fail',
  });
});

for (const value of ['0', 'false', 'FALSE', 'off', ' No ']) {
  test(`LUCHTA_TEST_SUBTASKS=${JSON.stringify(value)} turns subtasks off`, () => {
    const env = { LUCHTA_TEST_SUBTASKS: value };
    assert.equal(workerSettings({ runners: [], env }).subtasks, false);
  });
}

for (const value of ['1', 'true', '']) {
  test(`LUCHTA_TEST_SUBTASKS=${JSON.stringify(value)} leaves subtasks on`, () => {
    const env = { LUCHTA_TEST_SUBTASKS: value };
    assert.equal(workerSettings({ runners: [], env }).subtasks, true);
  });
}

test('concurrency and the trace path come from the environment', () => {
  const env = { LUCHTA_TEST_CONCURRENCY: '3', LUCHTA_TEST_TRACE: '/trace' };
  const settings = workerSettings({ runners: [], env });
  assert.equal(settings.concurrency, 3);
  assert.equal(settings.tracePath, '/trace');
});

test('options win over the environment', () => {
  const settings = workerSettings({
    runners: [],
    concurrency: 5,
    subtasks: true,
    tracePath: '/option',
    env: {
      LUCHTA_TEST_CONCURRENCY: '3',
      LUCHTA_TEST_SUBTASKS: '0',
      LUCHTA_TEST_TRACE: '/env',
    },
  });
  assert.equal(settings.concurrency, 5);
  assert.equal(settings.subtasks, true);
  assert.equal(settings.tracePath, '/option');
});

for (const value of [0, 1.5, Number.NaN]) {
  test(`${value} is refused as a concurrency or a batch size`, () => {
    const env = {};
    assert.throws(
      () => workerSettings({ runners: [], concurrency: value, env }),
      /concurrency must be a positive integer/,
    );
    assert.throws(
      () => workerSettings({ runners: [], subtaskBatch: value, env }),
      /subtaskBatch must be a positive integer/,
    );
  });
}

test('another value of unrecognized is refused', () => {
  for (const unrecognized of ['skip', '', null, true]) {
    assert.throws(
      () => workerSettings({ runners: [], env: {}, unrecognized: unrecognized as 'fail' }),
      /unrecognized must be 'fail' or 'pass'/,
    );
  }
  const env = {};
  assert.equal(workerSettings({ runners: [], env, unrecognized: 'pass' }).unrecognized, 'pass');
  assert.equal(workerSettings({ runners: [], env, unrecognized: undefined }).unrecognized, 'fail');
});
