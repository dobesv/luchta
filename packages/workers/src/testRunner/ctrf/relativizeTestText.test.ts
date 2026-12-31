import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import { pathToFileURL } from 'node:url';
import { relativizeTestText } from './relativizeTestText.ts';

void test('rewrites every absolute repo path in failure text', () => {
  const root = path.join(path.sep, 'repo');
  const absolute = path.join(root, 'packages/example/failure.test.ts');
  assert.equal(
    relativizeTestText(`at ${absolute}:12\ncaused by ${absolute}:8`, root),
    'at packages/example/failure.test.ts:12\ncaused by packages/example/failure.test.ts:8',
  );
});

void test('preserves undefined failure text', () => {
  assert.equal(relativizeTestText(undefined, '/repo'), undefined);
});

void test('relativizeTestText leaves the root alone inside a longer path', () => {
  const root = path.join(path.sep, 'app');
  const inRoot = (...parts: string[]) => path.join(root, ...parts);
  assert.equal(
    relativizeTestText(`at f (${inRoot('src', 'app', 'index.ts')}:1:2)`, root),
    `at f (${path.join('src', 'app', 'index.ts')}:1:2)`,
  );
  for (const text of ['http://localhost/app/x', 'http://app/x', 'lib/app/x', '/other/app/x']) {
    assert.equal(relativizeTestText(text, root), text);
  }
  for (const start of ['', '"', "'", '(', '=', ' ', '\n', ':']) {
    assert.equal(relativizeTestText(start + inRoot('x.js'), root), `${start}x.js`);
  }
});

void test('relativizeTestText shortens a file URL to a path', () => {
  for (const name of ['app', 'a b (c)']) {
    const root = path.join(path.sep, name);
    const url = pathToFileURL(path.join(root, 'src/a.js')).href;
    assert.equal(relativizeTestText(`at ${url}:3:4`, root), 'at src/a.js:3:4');
  }
  const other = pathToFileURL(path.join(path.sep, 'other', 'app', 'a.js')).href;
  assert.equal(relativizeTestText(other, path.join(path.sep, 'app')), other);
});
