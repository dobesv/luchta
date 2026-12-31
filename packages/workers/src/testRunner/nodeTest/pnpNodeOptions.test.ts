import assert from 'node:assert/strict';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test, { type TestContext } from 'node:test';
import { pathToFileURL } from 'node:url';
import { pnpNodeOptions } from './pnpNodeOptions.ts';

const hookFile = '.pnp.cjs';
const loaderFile = '.pnp.loader.mjs';

/** A workspace root holding `files`, with the paths its options name. */
const workspaceRoot = async (
  t: TestContext,
  files: readonly string[],
  name = 'root',
) => {
  const temp = await mkdtemp(path.join(tmpdir(), 'pnp-node-options-'));
  t.after(() => rm(temp, { recursive: true, force: true }));
  const root = path.join(temp, name);
  await mkdir(root);
  for (const file of files) {
    await writeFile(path.join(root, file), '');
  }
  return {
    root,
    hook: path.join(root, hookFile),
    loader: pathToFileURL(path.join(root, loaderFile)).href,
  };
};

void test('a workspace without PnP leaves the options alone', async t => {
  const { root } = await workspaceRoot(t, []);
  assert.equal(pnpNodeOptions('--no-warnings', root), '--no-warnings');
  assert.equal(pnpNodeOptions(undefined, root), undefined);
});

void test('a workspace without the ESM loader gets the hook alone', async t => {
  const { root, hook } = await workspaceRoot(t, [hookFile]);
  assert.equal(pnpNodeOptions(undefined, root), `--require ${hook}`);
  assert.equal(
    pnpNodeOptions('--no-warnings', root),
    `--no-warnings --require ${hook}`,
  );
});

void test('a workspace with the ESM loader gets both', async t => {
  const { root, hook, loader } = await workspaceRoot(t, [hookFile, loaderFile]);
  assert.equal(
    pnpNodeOptions(undefined, root),
    `--require ${hook} --experimental-loader ${loader}`,
  );
});

void test('a hook path with spaces is quoted', async t => {
  const { root, hook } = await workspaceRoot(t, [hookFile], 'a b');
  assert.equal(pnpNodeOptions(undefined, root), `--require "${hook}"`);
});

void test('flags the options already have are not repeated', async t => {
  const { root, hook, loader } = await workspaceRoot(t, [hookFile, loaderFile]);
  for (const options of [
    `--require ${hook} --experimental-loader ${loader}`,
    `-r ${hook} --loader ${loader}`,
    `--no-warnings --require=${hook} --experimental-loader=${loader}`,
    `--require "${hook}" --experimental-loader "${loader}"`,
  ]) {
    assert.equal(pnpNodeOptions(options, root), options);
  }
  assert.equal(
    pnpNodeOptions(`--require ${hook}`, root),
    `--require ${hook} --experimental-loader ${loader}`,
  );
});

void test('a quoted hook path with spaces is not repeated', async t => {
  const { root, hook } = await workspaceRoot(t, [hookFile], 'a b');
  const options = `--require ${JSON.stringify(hook)}`;
  assert.equal(pnpNodeOptions(options, root), options);
});

void test("another project's hook does not count as this one's", async t => {
  const { root, hook } = await workspaceRoot(t, [hookFile]);
  const options = `--require ${hook}.other --import ${hook}`;
  assert.equal(pnpNodeOptions(options, root), `${options} --require ${hook}`);
});
