import assert from 'node:assert/strict';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { createIdleManager } from './idleGc.ts';

void test('fires onIdle after the idle window when no jobs are active', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 20,
    onIdle: () => {
      calls += 1;
    },
  });
  idle.jobStarted();
  idle.jobFinished();
  await delay(60);
  assert.ok(calls >= 1, `expected onIdle to fire, got ${calls}`);
  idle.stop();
});

void test('does not fire while a job is still active', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 20,
    onIdle: () => {
      calls += 1;
    },
  });
  idle.jobStarted();
  await delay(60);
  assert.equal(calls, 0);
  idle.stop();
});

void test('touch re-arms the timer', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 20,
    onIdle: () => {
      calls += 1;
    },
  });
  idle.touch();
  await delay(60);
  assert.ok(calls >= 1);
  idle.stop();
});

void test('stop prevents firing', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 20,
    onIdle: () => {
      calls += 1;
    },
  });
  idle.touch();
  idle.stop();
  await delay(60);
  assert.equal(calls, 0);
});

void test('fires onIdle immediately on drain to zero when shouldPurgeOnDrain is true', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 10_000, // long timer: only the drain trigger could fire this fast
    onIdle: () => {
      calls += 1;
    },
    shouldPurgeOnDrain: () => true,
  });
  idle.jobStarted();
  idle.jobFinished();
  await delay(5);
  assert.equal(calls, 1);
  idle.stop();
});

void test('does not fire on drain while another job is still active', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 10_000,
    onIdle: () => {
      calls += 1;
    },
    shouldPurgeOnDrain: () => true,
  });
  idle.jobStarted();
  idle.jobStarted();
  idle.jobFinished(); // one still active -> no immediate purge
  await delay(5);
  assert.equal(calls, 0);
  idle.stop();
});

void test('does not purge on drain when shouldPurgeOnDrain is false', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 10_000,
    onIdle: () => {
      calls += 1;
    },
    shouldPurgeOnDrain: () => false,
  });
  idle.jobStarted();
  idle.jobFinished();
  await delay(5);
  assert.equal(calls, 0);
  idle.stop();
});

void test('idleMs of 0 disables the timer (never fires)', async () => {
  let calls = 0;
  const idle = createIdleManager({
    idleMs: 0,
    onIdle: () => {
      calls += 1;
    },
  });
  idle.touch();
  idle.jobStarted();
  idle.jobFinished();
  await delay(60);
  assert.equal(calls, 0);
  idle.stop();
});
