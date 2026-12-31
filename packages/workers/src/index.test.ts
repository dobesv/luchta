import assert from 'node:assert/strict';
import { test } from 'node:test';
import * as root from './index.ts';
import * as sarif from './sarif/index.ts';
import * as testing from './testing/index.ts';

test('root exports exactly the public runtime values', () => {
  assert.deepEqual(Object.keys(root).sort(), [
    'accept', 'done', 'encodeResponse', 'log', 'parseMessage', 'progress',
    'prune', 'reject', 'relativizeOutputs', 'report', 'resolved', 'runWorker',
    'runWorkerMain', 'spawnSubtasks', 'splitArgs', 'subtaskDone',
    'subtasksOffered', 'targetFromRequest', 'targetFromResolve',
  ]);
});

test('subpath entry points export their helpers', () => {
  assert.deepEqual(Object.keys(sarif).sort(), ['findRepoRoot', 'relativizeSarifUris']);
  assert.deepEqual(Object.keys(testing).sort(), [
    'createRunnerTestContext', 'driveSubtaskWorker',
  ]);
});
