import assert from 'node:assert/strict';
import test from 'node:test';
import { parseNodeTestLine } from './parseNodeTestLine.ts';

const token = 'token ';
const result = '{"name":"works","status":"passed"}';

void test('reads a result that follows the token', () => {
  assert.deepEqual(parseNodeTestLine(`${token}${result}`, token), {
    name: 'works',
    status: 'passed',
  });
});

void test('ignores a line that does not start with the token', () => {
  for (const line of [result, ` ${token}${result}`, `other ${result}`]) {
    assert.equal(parseNodeTestLine(line, token), undefined, line);
  }
});

void test('ignores malformed results', () => {
  const malformed = [
    '',
    'null',
    '{',
    '{"name":"works"}',
    '{"name":1,"status":"passed"}',
  ];
  for (const text of malformed) {
    assert.equal(parseNodeTestLine(`${token}${text}`, token), undefined, text);
  }
});
