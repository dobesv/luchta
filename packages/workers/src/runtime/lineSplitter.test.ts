import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createLineSplitter } from './lineSplitter.ts';

void test('emits complete lines as chunks arrive, splitting mid-chunk', () => {
  const lines: string[] = [];
  const splitter = createLineSplitter(line => lines.push(line));
  splitter.push('al');
  splitter.push('pha\nbeta\nga');
  assert.deepEqual(lines, ['alpha', 'beta']);
  splitter.push('mma\n');
  assert.deepEqual(lines, ['alpha', 'beta', 'gamma']);
});

void test('flush emits a trailing unterminated line', () => {
  const lines: string[] = [];
  const splitter = createLineSplitter(line => lines.push(line));
  splitter.push('tail-no-newline');
  assert.deepEqual(lines, []);
  splitter.flush();
  assert.deepEqual(lines, ['tail-no-newline']);
});

void test('flush emits nothing when buffer is empty', () => {
  const lines: string[] = [];
  const splitter = createLineSplitter(line => lines.push(line));
  splitter.push('a\n');
  splitter.flush();
  assert.deepEqual(lines, ['a']);
});

void test('strips a trailing carriage return', () => {
  const lines: string[] = [];
  const splitter = createLineSplitter(line => lines.push(line));
  splitter.push('win\r\n');
  assert.deepEqual(lines, ['win']);
});
